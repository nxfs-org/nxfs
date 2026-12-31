// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Two neighbours that use no more than this together may be joined (SPACE 3).
pub(crate) const JOINED_FILL: usize = 3000;

/// Whether they must be (SPACE 5). Then the number of nodes follows from the
/// number of items.
pub(crate) fn must_join(tree: u64) -> bool {
    matches!(tree, EXTENT_TREE | DEVICE_TREE)
}

/// (`Key::MAX` is reserved: its encoding is the +infinity fence, FORMAT.md 4.)
fn can_be_item(key: &Key, val: &[u8]) -> bool {
    val.len() <= super::super::node::MAX_ITEM && *key != Key::MAX
}

impl<D: BlockDevice> Store<D> {
    /// Make the node behind `exp` writable in this transaction; returns its
    /// (possibly new) block.
    fn cow(&mut self, exp: &Expect) -> Result<u64> {
        if self.txn()?.dirty.contains_key(&exp.block) {
            return Ok(exp.block);
        }
        // Checked first, taken last: the allocation may read this very node,
        // if it belongs to the free-space tree.
        self.read_clean(exp)?;
        let nb = self.alloc_meta(exp.owner, exp.level)?;
        let mut n = self.take_clean(exp)?;
        // The copy belongs to the tree being modified.
        let shared = exp.owner >= FIRST_SUBVOL && self.refcount(exp.block)? > 1;
        n.owner = exp.owner;
        if shared {
            // Lazy refcounting (FORMAT 7.2): the old node stays for
            // its other referencers; the copy also references its children.
            self.ref_children(&n, 1)?;
            self.add_ref(exp.block, -1)?;
        } else {
            self.free_node(exp.owner, exp.block)?;
        }
        self.put_dirty(nb, DirtyNode::new(n))?;
        Ok(nb)
    }

    /// The extent item (or extent allocated in this transaction) holding
    /// `block`, as stored: start, length, stored refcount.
    fn extent_stored(&mut self, block: u64) -> Result<(u64, u64, u64)> {
        self.extent_stored_if(block, |_, _, _| true)
    }

    /// `extent_stored`, or `Corrupted` if its flags, owner and generation are
    /// not what the caller expects.
    fn extent_stored_if(
        &mut self,
        block: u64,
        expected: impl Fn(u32, &BackRef, u64) -> bool,
    ) -> Result<(u64, u64, u64)> {
        let t = self.txn()?;
        let tgen = t.tgen;
        #[cfg(test)]
        let linear = t
            .pending_alloc
            .iter()
            .find(|e| block >= e.start && block - e.start < e.len)
            .map(|e| e.start);
        let indexed = t
            .pending_alloc_index
            .find(block)
            .map(|index| &t.pending_alloc[index]);
        #[cfg(test)]
        debug_assert_eq!(indexed.map(|event| event.start), linear);
        let pending = indexed.map(|e| (e.start, e.len, expected(e.flags, &e.backref, tgen)));
        #[cfg(test)]
        TEST_PENDING_ALLOC_VISITED
            .with(|count| count.set(count.get() + usize::from(indexed.is_some())));
        let (start, len, stored) = match pending {
            Some((_, _, false)) => return Err(NxfsError::Corrupted),
            Some((s, l, true)) => (s, l, 1u64),
            None => {
                let (k, v) = self.extent_containing(block)?;
                if block - k.objectid >= k.offset {
                    return Err(NxfsError::Corrupted);
                }
                let item = ExtentItem::decode(&k, &v)?;
                if !expected(item.flags, &item.backref, item.generation) {
                    return Err(NxfsError::Corrupted);
                }
                (k.objectid, k.offset, item.refcount)
            }
        };
        Ok((start, len, stored))
    }

    #[cfg(test)]
    pub(crate) fn test_pending_alloc_visited() -> usize {
        TEST_PENDING_ALLOC_VISITED.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    pub(crate) fn test_reset_pending_alloc_visited() {
        TEST_PENDING_ALLOC_VISITED.with(|count| count.set(0));
    }

    /// The live piece of the extent containing `block` (the part no free in
    /// this transaction cut off, which becomes its own extent item at
    /// commit) and its effective refcount: stored + this transaction's
    /// delta for that piece. Deltas follow the pieces: a
    /// reference added to one piece never counts for another.
    pub fn extent_info(&mut self, block: u64) -> Result<(u64, u64, u64)> {
        let stored = self.extent_stored(block)?;
        self.live_extent(stored, block)
    }

    /// `extent_info` for a mapping in a plain subvolume (`None`), or in the
    /// encrypted one with this number. `Corrupted` if it does not fit its extent
    /// item (FORMAT 7.2): then one of the two is wrong, and nobody knows whose
    /// blocks these are.
    pub(crate) fn mapped_extent(
        &mut self,
        m: &Mapping,
        key_owner: Option<u64>,
    ) -> Result<(u64, u64, u64)> {
        let end = m.end()?;
        let stored = self.extent_stored_if(m.start, |flags, owner, generation| {
            flags & EXT_META == 0 && owner.fits(key_owner) && generation <= m.generation
        })?;
        let live = self.live_extent(stored, m.start)?;
        if m.len == 0 || end > live.0 + live.1 {
            return Err(NxfsError::Corrupted);
        }
        Ok(live)
    }

    /// `add_ref` for the extent of a mapping, if they fit.
    pub(crate) fn add_data_ref(
        &mut self,
        m: &Mapping,
        key_owner: Option<u64>,
        d: i64,
    ) -> Result<()> {
        self.mapped_extent(m, key_owner)?;
        self.add_ref(m.start, d)
    }

    fn live_extent(
        &mut self,
        (start, len, stored): (u64, u64, u64),
        block: u64,
    ) -> Result<(u64, u64, u64)> {
        let (ls, le) = self.live_run(start, len, block)?;
        let d = self.txn()?.ref_delta.get(&ls).copied().unwrap_or(0);
        let rc = stored.checked_add_signed(d).ok_or(NxfsError::Corrupted)?;
        Ok((ls, le - ls, rc))
    }

    /// A free of [start, start+len) cuts the live piece that holds it: its
    /// delta stays with the left remainder and is copied to the right one
    /// (a split copies the refcount, as `apply_free` does at commit), and
    /// goes with the piece if nothing remains.
    pub(super) fn rekey_delta_on_free(&mut self, start: u64, len: u64) -> Result<()> {
        let end = start.checked_add(len).ok_or(NxfsError::Corrupted)?;
        if self.txn()?.ref_delta.range(..end).next_back().is_none() {
            return Ok(());
        }
        let (es, el, _) = match self.extent_stored(start) {
            Ok(x) => x,
            Err(e @ (NxfsError::Io | NxfsError::NoMem)) => return Err(e),
            // Not a counted extent (nothing to re-key).
            Err(_) => return Ok(()),
        };
        let (ls, le) = self.live_run(es, el, start)?;
        let t = self.txn()?;
        let Some(d) = t.ref_delta.remove(&mut t.undo, &ls) else {
            return Ok(());
        };
        if ls < start {
            t.ref_delta.insert(&mut t.undo, ls, d);
        }
        if end < le {
            t.ref_delta.add(&mut t.undo, end, d);
        }
        Ok(())
    }

    /// The part of the extent [start, start+len) around `block` that no
    /// free in this transaction has cut off: at commit the extent item is
    /// split at every freed range, and this run becomes its own item.
    /// `Corrupted` if `block` itself was freed.
    pub fn live_run(&self, start: u64, len: u64, block: u64) -> Result<(u64, u64)> {
        let end = start.checked_add(len).ok_or(NxfsError::Corrupted)?;
        let (mut lo, mut hi) = (start, end);
        let Some(t) = self.txn.as_ref() else {
            return Ok((lo, hi));
        };
        let mut cur = start;
        while let Some((a, b)) = t.pinned.first_overlap(cur, end) {
            if b <= block {
                lo = lo.max(b);
                cur = b;
            } else if a > block {
                hi = hi.min(a);
                break;
            } else {
                return Err(NxfsError::Corrupted);
            }
        }
        Ok((lo, hi))
    }

    /// Whether any block of [s, s+len) was freed in this transaction.
    pub fn freed_in_txn(&self, s: u64, len: u64) -> bool {
        self.txn
            .as_ref()
            .is_some_and(|t| t.pinned.contains_any(s, s.saturating_add(len)))
    }

    /// Effective reference count of the extent containing `block`.
    pub fn refcount(&mut self, block: u64) -> Result<u64> {
        Ok(self.extent_info(block)?.2)
    }

    /// Record a reference-count change for the extent containing `block`.
    pub fn add_ref(&mut self, block: u64, d: i64) -> Result<()> {
        let (start, _, rc) = self.extent_info(block)?;
        if rc.checked_add_signed(d).is_none() {
            return Err(NxfsError::Corrupted);
        }
        let t = self.txn()?;
        t.ref_delta.add(&mut t.undo, start, d);
        Ok(())
    }

    /// Change by `d` the references a node holds on its children: child
    /// nodes for an internal node, data extents for a subvolume leaf.
    pub(super) fn ref_children(&mut self, node: &Node, d: i64) -> Result<()> {
        match &node.body {
            Body::Internal(v) => {
                let blocks: Vec<u64> = v.iter().map(|(_, p)| p.block).collect();
                for b in blocks {
                    self.add_ref(b, d)?;
                }
            }
            Body::Leaf(items) => {
                if node.owner >= FIRST_SUBVOL {
                    let key_owner = self.key_owner_of(node.owner);
                    let mut refs = Vec::new();
                    for (k, v) in items {
                        refs.extend(super::super::fs::leaf_data_refs(k, v)?);
                    }
                    for m in refs {
                        self.add_data_ref(&m, key_owner, d)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn take_dirty(&mut self, block: u64) -> Result<DirtyNode> {
        let t = self.txn()?;
        t.dirty
            .remove_dirty(&mut t.undo, block)?
            .ok_or(NxfsError::Invalid)
    }

    pub(super) fn put_dirty(&mut self, block: u64, dn: DirtyNode) -> Result<()> {
        let t = self.txn()?;
        t.dirty.insert_dirty(&mut t.undo, block, dn)
    }

    /// The node budget of a commit that frees many extents, or `None` where
    /// memory is no concern. The cache cap says how many nodes the caller
    /// wants in memory, so the same number is the budget. With a larger cap,
    /// `commit_blocks` can still bound the space that the commit takes.
    pub(crate) fn commit_budget(&self) -> Option<CommitBudget> {
        let limit = self.nc.with(|c| c.limit);
        let count_only = limit >= 256;
        let limit = if count_only {
            self.commit_blocks?
        } else {
            limit
        };
        Some(CommitBudget {
            limit: limit.max(32),
            count_only,
            nodes: BTreeSet::new(),
            extent: Vec::new(),
            free: Vec::new(),
            seen: 0,
            last: None,
            most: 0,
        })
    }

    /// Whether the running transaction should commit before it frees more:
    /// if the next free may need as many nodes as the largest one so far, and
    /// there is no room for that. (Taking an item out of a leaf that a
    /// snapshot shares changes the reference count of every extent in it.)
    #[inline(never)]
    pub(crate) fn commit_is_full(&self, budget: &mut Option<CommitBudget>) -> Result<bool> {
        let (Some(b), Some(t)) = (budget.as_mut(), self.txn.as_ref()) else {
            return Ok(false);
        };
        if t.dirty.len() >= b.limit {
            return Ok(true);
        }
        if b.count_only {
            let blocks = t.dirty.len() as u64 + self.settle_limit();
            return Ok(blocks >= b.limit as u64);
        }
        let new = &t.pending_free[b.seen.min(t.pending_free.len())..];
        let mut changed: Vec<u64> = new.iter().map(|f| f.0).collect();
        b.seen = t.pending_free.len();
        // Blocks that the commit frees: their bits change.
        let mut freed = changed.clone();
        changed.extend(t.ref_delta.keys());
        for start in changed {
            if t.dirty.len() + b.nodes.len() >= b.limit {
                return Ok(true); // no need to follow the rest
            }
            let key = Key::new(start, T_EXTENT, u64::MAX);
            self.count_path(EXTENT_TREE, key, &mut b.extent, &mut b.nodes, &mut freed)?;
        }
        while let Some(start) = freed.pop() {
            if t.dirty.len() + b.nodes.len() >= b.limit {
                return Ok(true);
            }
            let group = start / self.group_size() * self.group_size();
            let key = Key::new(group, T_GROUP, 0);
            self.count_path(GROUP_TREE, key, &mut b.free, &mut b.nodes, &mut freed)?;
        }
        let count = t.dirty.len() + b.nodes.len();
        if let Some(last) = b.last.replace(count) {
            b.most = b.most.max(count.saturating_sub(last));
        }
        Ok(count + b.most >= b.limit)
    }

    /// Count the nodes from the root of `tree` to the leaf `key` belongs to
    /// that are still clean; the blocks of new ones are added to `freed`.
    fn count_path(
        &self,
        tree: u64,
        key: Key,
        leaves: &mut Vec<(Key, Option<Key>)>,
        nodes: &mut BTreeSet<u64>,
        freed: &mut Vec<u64>,
    ) -> Result<()> {
        if leaves
            .iter()
            .any(|(low, high)| *low <= key && high.is_none_or(|h| key < h))
        {
            return Ok(());
        }
        let (root, _) = self.root_ptr(tree)?;
        let mut exp = self.root_expect_for(tree, root)?;
        for _ in 0..=MAX_TREE_DEPTH {
            let dirty = self.peek(exp.block).is_ok();
            if !dirty && nodes.insert(exp.block) {
                freed.push(exp.block);
            }
            let child = self.with_node(&exp, |n| {
                if n.is_leaf() {
                    leaves.push((n.low, n.high));
                    return Ok(None);
                }
                Self::child_expect(n, Self::child_index(n, &key)).map(Some)
            })?;
            match child {
                Some(e) => exp = e,
                None => return Ok(()),
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// A node of the running transaction, to read.
    pub(super) fn peek(&self, block: u64) -> Result<&DirtyNode> {
        self.txn
            .as_ref()
            .and_then(|t| t.dirty.get(&block))
            .ok_or(NxfsError::Invalid)
    }

    fn update_dirty(
        &mut self,
        block: u64,
        f: impl FnOnce(&mut DirtyNode) -> Result<()>,
    ) -> Result<()> {
        let t = self.txn()?;
        t.dirty.update(&mut t.undo, block, f)
    }

    /// Undo events of the running call so far.
    #[cfg(test)]
    pub(crate) fn test_undo_entries(&self) -> usize {
        let undo = self.txn.as_ref().and_then(|t| t.undo.as_ref());
        undo.map_or(0, |u| u.entry_count())
    }

    /// Journal an undo event that cannot be undone (tests of the guard).
    #[cfg(all(test, not(debug_assertions)))]
    pub(crate) fn test_break_undo(&mut self) {
        let undo = self.txn.as_mut().and_then(|t| t.undo.as_mut());
        undo.expect("active savepoint").push_unmatched();
    }

    pub(super) fn set_leaf_item(
        &mut self,
        block: u64,
        key: Key,
        value: Option<Vec<u8>>,
    ) -> Result<bool> {
        let t = self.txn()?;
        t.dirty.set_leaf_item(&mut t.undo, block, key, value)
    }

    pub(super) fn discard_dirty(&mut self, block: u64) -> Result<bool> {
        let t = self.txn()?;
        Ok(t.dirty.remove_dirty(&mut t.undo, block)?.is_some())
    }

    pub(super) fn set_root(&mut self, tree: u64, block: u64, level: u8) -> Result<()> {
        let kind = self.sort_of(tree).kind();
        let t = self.txn()?;
        let tgen = t.tgen;
        t.known.forget(tree);
        t.roots
            .insert(&mut t.undo, tree, TreePtr::open(block, tgen, level, kind));
        Ok(())
    }

    /// The leaf for `key`, copied. The path to it only if this had to go it.
    fn cow_leaf(&mut self, tree: u64, key: &Key) -> Result<(u64, Option<Path>)> {
        if let Some(block) = self.known_leaf(tree, key) {
            #[cfg(test)]
            assert_eq!(self.copied_path(tree, key)?.leaf(), block, "a stale leaf");
            return Ok((block, None));
        }
        let path = self.cow_path(tree, key)?;
        let block = path.leaf();
        let n = &self.peek(block)?.node;
        let leaf = KnownLeaf {
            tree,
            block,
            low: n.low,
            high: n.high,
        };
        self.txn()?.known.add(leaf);
        Ok((block, Some(path)))
    }

    pub(super) fn known_leaf(&self, tree: u64, key: &Key) -> Option<u64> {
        let holds = |low: &Key, high: &Option<Key>| low <= key && high.is_none_or(|h| *key < h);
        let t = self.txn.as_ref()?;
        let known = t.known.leaves.iter();
        known
            .filter(|l| l.tree == tree && holds(&l.low, &l.high))
            .map(|l| l.block)
            .find(|b| {
                t.dirty
                    .get(b)
                    .is_some_and(|dn| dn.node.is_leaf() && holds(&dn.node.low, &dn.node.high))
            })
    }

    /// CoW the path from the root to the leaf for `key`.
    #[inline(never)]
    pub(super) fn cow_path(&mut self, tree: u64, key: &Key) -> Result<Path> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(4);
        if is_tag_tree_id(tree) {
            self.copy_way_to_tags(tree)?; // (which comes back to here for another tree)
        }
        let mut path = Path::new(self.cow_root(tree)?);
        loop {
            let cur = path.leaf();
            let n = &self.peek(cur)?.node;
            if n.is_leaf() {
                return Ok(path);
            }
            let i = Self::child_index(n, key);
            let e = Self::child_expect(n, i)?;
            let cb = self.cow(&e)?;
            let tgen = self.txn()?.tgen;
            // Later calls of a batch find the child copied already: then
            // the parent does not change and needs no undo copy.
            if (cb, tgen) != (e.block, e.generation) {
                self.set_child(cur, i, TreePtr::open(cb, tgen, e.level, e.kind))?;
            }
            path.push(i, cb)?;
        }
    }

    /// The first step of `cow_path`: the block of the copied root node.
    #[inline(never)]
    fn cow_root(&mut self, tree: u64) -> Result<u64> {
        self.skip_root(tree)?;
        let root = self.root_of(tree)?;
        let rexp = self.root_expect_for(tree, root)?;
        let rb = self.cow(&rexp)?;
        if rb != root.block || root.generation != self.txn()?.tgen {
            self.set_root(tree, rb, root.level)?;
        }
        Ok(rb)
    }

    /// Child `i` of the copied node `block` is now at `ptr`.
    #[inline(never)]
    fn set_child(&mut self, block: u64, i: usize, ptr: TreePtr) -> Result<()> {
        self.update_dirty(block, |dn| {
            if let Body::Internal(v) = &mut dn.node.body {
                v[i].1 = ptr;
            }
            Ok(())
        })
    }

    /// Insert or replace an item.
    pub fn insert(&mut self, tree: u64, key: Key, val: &[u8]) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(2);
        let tree = self.map_tree(tree);
        let new = try_vec_from_slice(val);
        let r = new.and_then(|new| self.insert_inner(tree, key, new, None).map(|_| ()));
        self.poison_on(r)
    }

    /// `insert` for a value that nobody else needs.
    pub(crate) fn insert_vec(&mut self, tree: u64, key: Key, val: Vec<u8>) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(2);
        let tree = self.map_tree(tree);
        let r = self.insert_inner(tree, key, val, None).map(|_| ());
        self.poison_on(r)
    }

    /// Put `items` in the place of the item `old`, which must be there. They are in
    /// order, `old` itself may be one of them, and the tree has no other item from the
    /// first to the last of them: `Corrupted` if it has.
    pub(crate) fn replace(&mut self, tree: u64, old: &Key, items: &[(Key, &[u8])]) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(2);
        let tree = self.map_tree(tree);
        let r = self.replace_inner(tree, old, items);
        self.poison_on(r)
    }

    fn replace_inner(&mut self, tree: u64, old: &Key, items: &[(Key, &[u8])]) -> Result<()> {
        debug_assert!(items.is_sorted_by(|a, b| a.0 < b.0));
        if items.iter().any(|(k, v)| !can_be_item(k, v)) {
            return Err(NxfsError::Invalid);
        }
        #[cfg(test)]
        if TEST_NO_NEW_ITEMS.with(core::cell::Cell::get)
            && tree >= 256
            && items.iter().any(|(k, _)| k != old)
        {
            return Err(NxfsError::NoSpace);
        }
        let (leaf, path) = self.cow_leaf(tree, old)?;
        let (low, high) = {
            let n = &self.peek(leaf)?.node;
            (n.low, n.high)
        };
        // Those that belong into this leaf; for the others see below.
        let from = items.partition_point(|(k, _)| *k < low);
        let to = items.partition_point(|(k, _)| high.is_none_or(|h| *k < h));
        let here = items.get(from..to).ok_or(NxfsError::Corrupted)?;
        let stays = here.iter().any(|(k, _)| k == old);
        let was = self.use_in_leaf(leaf, tree, old)?;
        if !stays {
            if !self.set_leaf_item(leaf, *old, None)? {
                return Err(NxfsError::Corrupted);
            }
            self.count_use(was, FeatureUse::default())?;
        }
        for (k, v) in here {
            let replaced = self.set_leaf_item(leaf, *k, Some(try_vec_from_slice(v)?))?;
            if replaced != (k == old) {
                return Err(NxfsError::Corrupted);
            }
            let was = if k == old { was } else { FeatureUse::default() };
            self.count_use(was, feature_use(tree, k, v))?;
        }
        if tree == EXTENT_TREE {
            let n = &mut self.txn()?.counts.extents;
            *n = n.saturating_add(here.len() as u64).saturating_sub(1);
        }
        if !self.peek(leaf)?.node.fits() {
            self.split_leaf(tree, old, path)?;
        } else if !stays || must_join(tree) {
            self.tidy_leaf(tree, old, path)?;
        }
        for (k, v) in items[..from].iter().chain(&items[to..]) {
            if self.insert_inner(tree, *k, try_vec_from_slice(v)?, None)? {
                return Err(NxfsError::Corrupted);
            }
        }
        Ok(())
    }

    /// Insert an item, or change the first `known` bytes of the one that is there:
    /// what a later version has put behind them stays (COMPATIBILITY 4).
    pub(crate) fn insert_over(
        &mut self,
        tree: u64,
        key: Key,
        val: &[u8],
        known: usize,
    ) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(2);
        let tree = self.map_tree(tree);
        let new = try_vec_from_slice(val);
        let r = new.and_then(|new| self.insert_inner(tree, key, new, Some(known)).map(|_| ()));
        self.poison_on(r)
    }

    /// Insert an item that must be new: `Corrupted` if there is one with `key`.
    pub(crate) fn insert_new(&mut self, tree: u64, key: Key, val: &[u8]) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(2);
        let tree = self.map_tree(tree);
        let new = try_vec_from_slice(val);
        let r = match new.and_then(|new| self.insert_inner(tree, key, new, None)) {
            Ok(true) => Err(NxfsError::Corrupted),
            r => r.map(|_| ()),
        };
        self.poison_on(r)
    }

    /// Whether an item was replaced. With `known`, only so many bytes of it.
    fn insert_inner(
        &mut self,
        tree: u64,
        key: Key,
        mut new: Vec<u8>,
        known: Option<usize>,
    ) -> Result<bool> {
        if !can_be_item(&key, &new) {
            return Err(NxfsError::Invalid);
        }
        let (leaf_b, path) = self.cow_leaf(tree, &key)?;
        #[cfg(test)]
        if TEST_NO_NEW_ITEMS.with(core::cell::Cell::get)
            && tree >= 256
            && let Body::Leaf(items) = &self.peek(leaf_b)?.node.body
            && items.binary_search_by(|(k, _)| k.cmp(&key)).is_err()
        {
            return Err(NxfsError::NoSpace);
        }
        if let Some(known) = known
            && let Body::Leaf(items) = &self.peek(leaf_b)?.node.body
            && let Ok(i) = items.binary_search_by(|(k, _)| k.cmp(&key))
            && let Some(rest) = items[i].1.get(known..)
        {
            new.truncate(known);
            new.try_reserve_exact(rest.len()).map_err(|_| no_mem())?;
            new.extend_from_slice(rest);
        }
        let old = self.use_in_leaf(leaf_b, tree, &key)?;
        let now = feature_use(tree, &key, &new);
        let replaced = self.set_leaf_item(leaf_b, key, Some(new))?;
        self.count_use(old, now)?;
        if !self.peek(leaf_b)?.node.fits() {
            self.split_leaf(tree, &key, path)?;
        } else if replaced && must_join(tree) {
            self.tidy_leaf(tree, &key, path)?; // it may be shorter now
        }
        if tree == EXTENT_TREE && !replaced {
            self.txn()?.counts.extents += 1;
        }
        Ok(replaced)
    }

    /// Write the path to the first item from `from` on again, as it is. Then every
    /// pointer on it is right, and neighbours are joined as after any change.
    pub(crate) fn write_path_again(&mut self, tree: u64, from: &Key) -> Result<()> {
        if let Some((key, val)) = self.seek_ge(tree, from)? {
            return self.insert(tree, key, &val);
        }
        // An empty tree: only its root.
        self.insert(tree, Key::MIN, &[])?;
        self.delete_existing(tree, &Key::MIN)
    }

    /// Damage for tests: another `fill` in the pointer to child `i` of the root.
    #[cfg(any(test, feature = "test-internals"))]
    #[allow(dead_code)]
    pub(crate) fn test_set_fill(&mut self, tree: u64, i: usize, fill: u16) -> Result<()> {
        let root = self.root_of(tree)?;
        let root = self.cow(&self.root_expect_for(tree, root)?)?;
        let old = self.root_of(tree)?;
        if old.block != root {
            self.set_root(tree, root, old.level)?;
        }
        self.update_dirty(root, |dn| match &mut dn.node.body {
            Body::Internal(children) => {
                children[i].1.fill = fill;
                Ok(())
            }
            Body::Leaf(_) => Err(NxfsError::Invalid),
        })
    }

    /// What the item with `key` in the leaf `block` adds to the numbers in the slot.
    fn use_in_leaf(&self, block: u64, tree: u64, key: &Key) -> Result<FeatureUse> {
        if !matches!(
            (tree, key.ty),
            (EXTENT_TREE, T_EXTENT) | (ROOT_TREE, T_SUBVOL)
        ) {
            return Ok(FeatureUse::default());
        }
        let Body::Leaf(items) = &self.peek(block)?.node.body else {
            return Err(NxfsError::Corrupted);
        };
        let i = items.binary_search_by(|(k, _)| k.cmp(key));
        Ok(i.map_or(FeatureUse::default(), |i| {
            feature_use(tree, key, &items[i].1)
        }))
    }

    /// An item that was `old` is `now`.
    fn count_use(&mut self, old: FeatureUse, now: FeatureUse) -> Result<()> {
        if old == now {
            return Ok(());
        }
        let t = self.txn()?;
        let count = |n: &mut u64, old: bool, now: bool| {
            *n = n.saturating_sub(old.into()).saturating_add(now.into());
        };
        count(&mut t.counts.lz4, old.lz4, now.lz4);
        count(&mut t.counts.encrypted, old.encrypted, now.encrypted);
        t.work |= now.work;
        Ok(())
    }

    /// Delete an item; Ok(false) if absent.
    pub fn delete(&mut self, tree: u64, key: &Key) -> Result<bool> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(3);
        let tree = self.map_tree(tree);
        let r = self.delete_inner(tree, key);
        self.poison_on(r)
    }

    fn delete_inner(&mut self, tree: u64, key: &Key) -> Result<bool> {
        self.root_of(tree)?;
        if !self.get_with_shared(tree, key, |v| Ok(v.is_some()))? {
            return Ok(false);
        }
        self.delete_existing_inner(tree, key)?;
        Ok(true)
    }

    /// Delete an item whose existence was established by the caller from
    /// state in the same transaction. Avoids a second B-tree lookup.
    pub(crate) fn delete_existing(&mut self, tree: u64, key: &Key) -> Result<()> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(3);
        let tree = self.map_tree(tree);
        let r = self.delete_existing_inner(tree, key);
        self.poison_on(r)
    }

    fn delete_existing_inner(&mut self, tree: u64, key: &Key) -> Result<()> {
        let (leaf_b, path) = self.cow_leaf(tree, key)?;
        let old = self.use_in_leaf(leaf_b, tree, key)?;
        if !self.set_leaf_item(leaf_b, *key, None)? {
            return Err(NxfsError::Corrupted);
        }
        self.count_use(old, FeatureUse::default())?;
        if tree == EXTENT_TREE {
            let n = &mut self.txn()?.counts.extents;
            *n = n.saturating_sub(1);
        }
        self.tidy_leaf(tree, key, path)
    }

    /// The leaf with `key` has too many items.
    fn split_leaf(&mut self, tree: u64, key: &Key, path: Option<Path>) -> Result<()> {
        let path = match path {
            Some(path) => path,
            None => self.copied_path(tree, key)?,
        };
        let parts = self.fix_overflow(tree, &path)?;
        if must_join(tree) {
            // Each half may fit together with a neighbour of the whole one.
            for key in parts {
                let path = self.copied_path(tree, &key)?;
                self.tidy(tree, &path)?;
            }
        }
        Ok(())
    }

    /// `tidy` for the leaf with `key`, which can have got smaller.
    fn tidy_leaf(&mut self, tree: u64, key: &Key, path: Option<Path>) -> Result<()> {
        let path = match path {
            Some(path) => path,
            None => self.copied_path(tree, key)?,
        };
        self.tidy(tree, &path)
    }

    /// Split over-full nodes bottom-up along the path. Returns the first key of
    /// each part, also of those that stay where they are.
    #[inline(never)]
    fn fix_overflow(&mut self, tree: u64, path: &Path) -> Result<Vec<Key>> {
        let sort = self.sort_of(tree);
        let kind = sort.kind();
        let blocks = path.blocks();
        let mut level = blocks.len() - 1;
        let mut lows = Vec::new();
        loop {
            let b = blocks[level];
            let node = &self.peek(b)?.node;
            if node.fits() {
                return Ok(lows);
            }
            let parts = split_node(node.try_clone()?)?;
            // Allocation reads the free-space tree, so every block is
            // allocated while the tree is still consistent (the over-full
            // node in place, parents unchanged); only then is it rewired.
            let mut nbs = Vec::new();
            lows.extend(parts.iter().map(|p| p.low));
            for p in &parts[1..] {
                nbs.push(self.alloc_meta(p.owner, p.level)?);
            }
            let root_owner = self.tree_owner(tree)?;
            let new_root = if level == 0 {
                Some(self.alloc_meta(root_owner, parts[0].level + 1)?)
            } else {
                None
            };
            self.take_dirty(b)?;
            let mut news: Vec<(Key, u64, u8)> = Vec::new();
            for (i, p) in parts.into_iter().enumerate() {
                let nb = if i == 0 {
                    b
                } else {
                    news.push((p.low, nbs[i - 1], p.level));
                    nbs[i - 1]
                };
                self.put_dirty(nb, DirtyNode::new(p))?;
            }
            let tgen = self.txn()?.tgen;
            if let Some(rb) = new_root {
                // Root split: new root above.
                let old = self.take_dirty(b)?;
                let lvl = old.node.level;
                let mut entries = alloc::vec![(Key::MIN, TreePtr::open(b, tgen, lvl, kind))];
                for (k, nb, l) in &news {
                    entries.push((*k, TreePtr::open(*nb, tgen, *l, kind)));
                }
                self.put_dirty(b, old)?;
                let root = DirtyNode::new(Node {
                    sort,
                    owner: root_owner,
                    level: lvl + 1,
                    low: Key::MIN,
                    high: None,
                    kept: Default::default(),
                    body: Body::Internal(entries),
                });
                self.put_dirty(rb, root)?;
                self.set_root(tree, rb, lvl + 1)?;
                // (Its few children always fit.)
                return Ok(lows);
            }
            let pb = blocks[level - 1];
            let i = path.child(level - 1);
            let mut parent = self.take_dirty(pb)?;
            if let Body::Internal(v) = &mut parent.node.body {
                make_room(v, news.len(), sort);
                for (j, (k, nb, l)) in news.into_iter().enumerate() {
                    v.insert(i + 1 + j, (k, TreePtr::open(nb, tgen, l, kind)));
                }
            }
            self.put_dirty(pb, parent)?;
            level -= 1;
        }
    }

    /// The path from the root to `key` as far as this transaction has copied it.
    fn copied_path(&mut self, tree: u64, key: &Key) -> Result<Path> {
        let mut path = Path::new(self.root_of(tree)?.block);
        loop {
            let node = &self.peek(path.leaf())?.node;
            let Body::Internal(children) = &node.body else {
                return Ok(path);
            };
            let i = Self::child_index(node, key);
            let block = children.get(i).ok_or(NxfsError::Corrupted)?.1.block;
            if self.peek(block).is_err() {
                return Ok(path);
            }
            path.push(i, block)?;
        }
    }

    /// After a change that made the nodes on a copied path smaller: take away the
    /// empty ones and join neighbours, from the bottom to the root (FORMAT 5,
    /// SPACE 3 and 5).
    #[inline(never)]
    fn tidy(&mut self, tree: u64, path: &Path) -> Result<()> {
        let blocks = path.blocks();
        for level in (1..blocks.len()).rev() {
            let (parent, i) = (blocks[level - 1], path.child(level - 1));
            if self.peek(blocks[level])?.node.is_empty() {
                self.drop_empty_child(parent, i)?;
                continue;
            }
            let with_left = i > 0 && self.join_all(tree, parent, i - 1)?;
            self.join_all(tree, parent, i - usize::from(with_left))?;
        }
        self.tidy_root(tree)
    }

    /// `join` for the children `i` and `i + 1` of `parent`. Where neighbours must
    /// be joined, also those that become neighbours by it: the last child of the
    /// left node and the first one of the right node, and so on downwards.
    fn join_all(&mut self, tree: u64, parent: u64, i: usize) -> Result<bool> {
        let mut seam = self.join(tree, parent, i)?;
        let joined = seam.is_some();
        while must_join(tree)
            && let Some((block, left)) = seam
        {
            seam = match self.peek(block)?.node.body {
                Body::Internal(_) => self.join(tree, block, left - 1)?,
                Body::Leaf(_) => None,
            };
        }
        Ok(joined)
    }

    /// What the node behind `p` uses, without reading it.
    fn fill_of(&self, p: &TreePtr) -> usize {
        self.peek(p.block)
            .map_or(p.fill, |dn| dn.node.fill())
            .into()
    }

    /// Join the children `i` and `i + 1` of `parent`, if there are two, they fit
    /// together and the limit of the commit covers it. Returns the joined node and
    /// how many entries of it come from the left one.
    fn join(&mut self, tree: u64, parent: u64, i: usize) -> Result<Option<(u64, usize)>> {
        let node = &self.peek(parent)?.node;
        let Body::Internal(children) = &node.body else {
            return Err(NxfsError::Corrupted);
        };
        let Some([(_, l), (_, r)]) = children.get(i..).and_then(|c| c.first_chunk()) else {
            return Ok(None);
        };
        if self.fill_of(l) + self.fill_of(r) > JOINED_FILL {
            return Ok(None);
        }
        let l = Self::child_expect(node, i)?;
        let r = Self::child_expect(node, i + 1)?;
        let (l_new, r_new) = (self.peek(l.block).is_ok(), self.peek(r.block).is_ok());
        if !is_volume_tree(tree) {
            // (A shared one would stay where it is, and each of its children get one
            // more reference.)
            let old = if l_new { r.block } else { l.block };
            if !(l_new || r_new) {
                return Ok(None);
            }
            if !(l_new && r_new) && (!self.join_old || but_no_mem(self.refcount(old))? != Some(1)) {
                return Ok(None);
            }
        }
        // One that cannot be read stays as it is.
        let Some(right) = but_no_mem(self.load_held(&r))? else {
            return Ok(None);
        };
        let Some(mut whole) = but_no_mem(self.load_held(&l))? else {
            return Ok(None);
        };
        if usize::from(whole.fill()) + usize::from(right.fill()) > JOINED_FILL {
            return Ok(None); // the pointer was wrong
        }
        // Both go into the one that is new already. (The copy of a node belongs to
        // the tree that is changed, whoever wrote the old one.)
        let from_left = whole.len();
        (whole.owner, whole.high) = (l.owner, right.high);
        let sort = whole.sort;
        match (&mut whole.body, &right.body) {
            (Body::Leaf(a), Body::Leaf(b)) => {
                make_room(a, b.len(), sort);
                a.extend(b.iter().cloned());
            }
            (Body::Internal(a), Body::Internal(b)) => {
                make_room(a, b.len(), sort);
                a.extend(b.iter().cloned());
            }
            _ => return Err(NxfsError::Corrupted),
        }
        let (block, gone) = if l_new || !r_new {
            (self.cow(&l)?, &r)
        } else {
            (r.block, &l)
        };
        let tgen = self.txn()?.tgen;
        self.update_dirty(parent, |dn| {
            if let Body::Internal(children) = &mut dn.node.body {
                children[i].1 = TreePtr::open(block, tgen, l.level, l.kind);
                children.remove(i + 1);
            }
            Ok(())
        })?;
        self.take_dirty(block)?;
        self.put_dirty(block, DirtyNode::new(whole))?;
        self.discard_dirty(gone.block)?;
        self.free_node(gone.owner, gone.block)?;
        Ok(Some((block, from_left)))
    }

    /// Take the empty child `i` out of `parent`. A neighbour becomes responsible
    /// for its keys; if it is not new, nothing in it changes.
    fn drop_empty_child(&mut self, parent: u64, i: usize) -> Result<()> {
        let gone = Self::child_expect(&self.peek(parent)?.node, i)?;
        self.update_dirty(parent, |dn| {
            let low = dn.node.low;
            if let Body::Internal(children) = &mut dn.node.body {
                children.remove(i);
                if let Some(first) = children.first_mut() {
                    first.0 = low;
                }
            }
            Ok(())
        })?;
        self.discard_dirty(gone.block)?;
        self.free_node(gone.owner, gone.block)?;
        // The new nodes at that edge get the limits that their parents give them.
        let (mut above, mut i) = (parent, i.saturating_sub(1));
        while !self.peek(above)?.node.is_empty() {
            let e = Self::child_expect(&self.peek(above)?.node, i)?;
            let Ok(dn) = self.peek(e.block) else { break };
            let (n, low) = (&dn.node, e.low);
            if (n.low, n.high) == (low, e.high) {
                break;
            }
            i = if n.low == low {
                n.len().saturating_sub(1)
            } else {
                0
            };
            let leaf = n.is_leaf();
            self.update_dirty(e.block, |dn| {
                dn.node.set_limits(low, e.high);
                Ok(())
            })?;
            if leaf {
                break;
            }
            above = e.block;
        }
        Ok(())
    }

    /// A root without children becomes an empty leaf. The only child of a root
    /// takes its place if this transaction has copied it; if not, the next change
    /// goes through it and does that (`cow_path`).
    fn tidy_root(&mut self, tree: u64) -> Result<()> {
        loop {
            let root = self.root_of(tree)?;
            let Ok(dn) = self.peek(root.block) else {
                return Ok(());
            };
            let child = match &dn.node.body {
                Body::Internal(children) if children.is_empty() => {
                    self.update_dirty(root.block, |dn| {
                        dn.node.level = 0;
                        dn.node.body = Body::Leaf(Vec::new());
                        Ok(())
                    })?;
                    return self.set_root(tree, root.block, 0);
                }
                Body::Internal(children) if children.len() == 1 => children[0].1,
                _ => return Ok(()),
            };
            if self.peek(child.block).is_err() {
                return Ok(());
            }
            self.discard_dirty(root.block)?;
            self.free_node(tree, root.block)?;
            self.set_root(tree, child.block, child.level)?;
        }
    }

    /// The only child of a root that is not new takes its place before the first
    /// change: the root is not copied (SPACE 3).
    fn skip_root(&mut self, tree: u64) -> Result<()> {
        loop {
            let root = self.root_of(tree)?;
            if self.peek(root.block).is_ok() {
                return Ok(());
            }
            let expect = self.root_expect_for(tree, root)?;
            let child = self.with_node(&expect, |n| match &n.body {
                Body::Internal(children) if children.len() == 1 => {
                    Self::child_expect(n, 0).map(Some)
                }
                _ => Ok(None),
            })?;
            let Some(child) = child else { return Ok(()) };
            let shared = expect.owner >= FIRST_SUBVOL && self.refcount(root.block)? > 1;
            if shared {
                // The other trees keep the root, and with it the child.
                self.add_ref(child.block, 1)?;
                self.add_ref(root.block, -1)?;
            }
            let block = self.cow(&child)?;
            if !shared {
                self.free_node(expect.owner, root.block)?;
            }
            self.set_root(tree, block, child.level)?;
        }
    }
}
