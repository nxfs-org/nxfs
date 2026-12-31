// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    #[inline]
    fn leaf_get(n: &Node, key: &Key) -> Result<Option<Vec<u8>>> {
        let Body::Leaf(v) = &n.body else {
            return Err(NxfsError::Corrupted);
        };
        match v.binary_search_by(|(k, _)| k.cmp(key)) {
            Ok(i) => Ok(Some(try_vec_from_slice(&v[i].1)?)),
            Err(_) => Ok(None),
        }
    }

    #[inline]
    fn leaf_seek_ge(n: &Node, k: &Key) -> Result<(Option<Key>, Option<OwnedItem>)> {
        let Body::Leaf(v) = &n.body else {
            return Err(NxfsError::Corrupted);
        };
        let i = match v.binary_search_by(|(x, _)| x.cmp(k)) {
            Ok(i) | Err(i) => i,
        };
        let item = match v.get(i) {
            Some((fk, fv)) => Some((*fk, try_vec_from_slice(fv)?)),
            None => None,
        };
        Ok((n.high, item))
    }

    #[inline]
    fn leaf_seek_le(n: &Node, k: &Key) -> Result<(Key, Option<OwnedItem>)> {
        let Body::Leaf(v) = &n.body else {
            return Err(NxfsError::Corrupted);
        };
        let i = match v.binary_search_by(|(x, _)| x.cmp(k)) {
            Ok(i) => Some(i),
            Err(0) => None,
            Err(i) => Some(i - 1),
        };
        let item = match i {
            Some(i) => {
                let (fk, fv) = v.get(i).ok_or(NxfsError::Corrupted)?;
                Some((*fk, try_vec_from_slice(fv)?))
            }
            None => None,
        };
        Ok((n.low, item))
    }

    #[inline]
    fn leaf_range_visit(
        node: &Node,
        k: &Key,
        hi: Key,
        limit: usize,
        count: &mut usize,
        visit: &mut impl FnMut(&Key, &[u8]) -> Result<bool>,
    ) -> Result<(Option<Key>, bool, bool)> {
        let Body::Leaf(items) = &node.body else {
            return Err(NxfsError::Corrupted);
        };
        let start = match items.binary_search_by(|(key, _)| key.cmp(k)) {
            Ok(at) | Err(at) => at,
        };
        let mut at_hi = false;
        let mut stopped = false;
        for (key, value) in &items[start..] {
            if *key >= hi {
                at_hi = true;
                break;
            }
            if *count == limit {
                break;
            }
            *count += 1;
            if !visit(key, value)? {
                stopped = true;
                break;
            }
        }
        Ok((node.high, at_hi, stopped))
    }

    #[inline]
    fn leaf_range_chunk(
        node: &Node,
        k: &Key,
        hi: Key,
        rem: usize,
    ) -> Result<(Option<Key>, bool, Vec<OwnedItem>)> {
        let Body::Leaf(items) = &node.body else {
            return Err(NxfsError::Corrupted);
        };
        let start = match items.binary_search_by(|(key, _)| key.cmp(k)) {
            Ok(at) | Err(at) => at,
        };
        let take = rem.min(items.len() - start);
        let end = items[start..]
            .iter()
            .take(take)
            .take_while(|(key, _)| *key < hi)
            .count();
        // Stop at `hi` inside this leaf: the next leaf holds only larger keys,
        // so walking on would scan the rest of the tree.
        let at_hi = items.get(start + end).is_some_and(|(key, _)| *key >= hi);
        let mut copied = try_vec_with_capacity(end)?;
        for (ck, cv) in &items[start..start + end] {
            copied.push((*ck, try_vec_from_slice(cv)?));
        }
        Ok((node.high, at_hi, copied))
    }

    /// Run `f` on the leaf containing (or that would contain) `key`,
    /// borrowing every node on the way down (`with_node`).
    fn find_leaf<R>(
        &self,
        tree: u64,
        root: TreePtr,
        key: &Key,
        f: impl FnOnce(&Node) -> Result<R>,
    ) -> Result<R> {
        enum Step<R> {
            Leaf(R),
            Child(Expect),
        }
        // (Not for an older root of the tree.)
        if let Some(t) = &self.txn
            && t.roots.get(&tree).is_some_and(|p| p.block == root.block)
            && let Some(block) = self.known_leaf(tree, key)
        {
            return f(&self.peek(block)?.node);
        }
        let mut exp = self.root_expect_for(tree, root)?;
        let mut f = Some(f);
        // The root and at most MAX_TREE_DEPTH levels below it.
        for _ in 0..=MAX_TREE_DEPTH {
            let step = self.with_node(&exp, |n| {
                if n.is_leaf() {
                    let f = f.take().ok_or(NxfsError::Invalid)?;
                    return f(n).map(Step::Leaf);
                }
                Self::child_expect(n, Self::child_index(n, key)).map(Step::Child)
            })?;
            match step {
                Step::Leaf(r) => return Ok(r),
                Step::Child(e) => exp = e,
            }
        }
        Err(NxfsError::Corrupted)
    }

    /// Tell the device that the leaves of `tree` from `key` on, at
    /// most `most`, are likely to be read next. Those behind other parents
    /// are left out. Only a hint: an error shows when the leaf is read.
    pub(crate) fn will_need_leaves(&self, tree: u64, key: &Key, most: usize) {
        if !self.dev.reads_early() {
            return;
        }
        let Ok((root, _)) = self.root_ptr(tree) else {
            return;
        };
        let Ok(mut exp) = self.root_expect_for(tree, root) else {
            return;
        };
        while exp.level > 0 {
            let next = self.with_node(&exp, |n| {
                let first = Self::child_index(n, key);
                let child = Self::child_expect(n, first)?;
                if child.level == 0
                    && let Body::Internal(v) = &n.body
                {
                    for (_, p) in v.iter().skip(first).take(most) {
                        if p.block >= FIRST_DATA_BLOCK
                            && p.block < self.data_end()
                            && !self.nc.with(|c| c.has(p.block))
                            && !self
                                .txn
                                .as_ref()
                                .is_some_and(|t| t.dirty.contains_key(&p.block))
                        {
                            self.dev.read_early(p.block);
                        }
                    }
                }
                Ok(child)
            });
            match next {
                Ok(child) if child.level < exp.level => exp = child,
                _ => return,
            }
        }
    }

    /// The pointer of the live tree to node `block` at `level`, found by
    /// descending `tree` by the first key `low` of the node. `None` if the
    /// pointer at that level names another block. Scrub uses it to tell the
    /// current copy of a node from a stale one.
    pub fn pointer_to_node(
        &mut self,
        tree: u64,
        level: u8,
        low: &Key,
        block: u64,
    ) -> Result<Option<TreePtr>> {
        let mapped = self.map_tree(tree);
        let root = self.root_of(mapped)?;
        let mut exp = self.root_expect_for(mapped, root)?;
        while exp.level > level {
            let n = self.load_held(&exp)?;
            exp = Self::child_expect(&n, Self::child_index(&n, low))?;
        }
        Ok((exp.level == level && exp.block == block).then(|| exp.ptr()))
    }

    pub fn get(&mut self, tree: u64, key: &Key) -> Result<Option<Vec<u8>>> {
        let mapped = self.map_tree(tree);
        let root = self.root_of(mapped)?;
        self.get_in(mapped, root, key)
    }

    /// `get` through `&self` (shared readers): the root is not recorded in
    /// the transaction.
    pub fn get_shared(&self, tree: u64, key: &Key) -> Result<Option<Vec<u8>>> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        self.get_in(mapped, root, key)
    }

    /// Borrow the value of `key` directly from its leaf without copying.
    pub(crate) fn get_with_shared<R>(
        &self,
        tree: u64,
        key: &Key,
        f: impl FnOnce(Option<&[u8]>) -> Result<R>,
    ) -> Result<R> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        self.with_item_in(mapped, root, key, f)
    }

    /// `get_with_shared` in the mapped tree `tree` with the root `root`.
    pub(super) fn with_item_in<R>(
        &self,
        tree: u64,
        root: TreePtr,
        key: &Key,
        f: impl FnOnce(Option<&[u8]>) -> Result<R>,
    ) -> Result<R> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(0);
        self.find_leaf(tree, root, key, |n| {
            let Body::Leaf(v) = &n.body else {
                return Err(NxfsError::Corrupted);
            };
            let hit = v
                .binary_search_by(|(k, _)| k.cmp(key))
                .ok()
                .map(|i| v[i].1.as_slice());
            f(hit)
        })
    }

    pub(super) fn get_in(&self, tree: u64, root: TreePtr, key: &Key) -> Result<Option<Vec<u8>>> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(0);
        self.find_leaf(tree, root, key, |n| Self::leaf_get(n, key))
    }

    /// First item with key >= `key`, wherever it is. Who wants only items of one file, or
    /// of one kind, takes `first_in`.
    pub fn seek_ge(&mut self, tree: u64, key: &Key) -> Result<Option<(Key, Vec<u8>)>> {
        self.first_in(tree, key, &Key::MAX)
    }

    /// `seek_ge` through `&self` (shared readers).
    pub fn seek_ge_shared(&self, tree: u64, key: &Key) -> Result<Option<(Key, Vec<u8>)>> {
        self.first_in_shared(tree, key, &Key::MAX)
    }

    /// First item with `lo <= key < hi`. A leaf that begins at `hi` or later is not read:
    /// if it is damaged, that is nothing to who asks here.
    pub(crate) fn first_in(
        &mut self,
        tree: u64,
        lo: &Key,
        hi: &Key,
    ) -> Result<Option<(Key, Vec<u8>)>> {
        let mapped = self.map_tree(tree);
        let root = self.root_of(mapped)?;
        self.first_in_root(mapped, root, lo, hi)
    }

    /// `first_in` through `&self` (shared readers).
    pub(crate) fn first_in_shared(
        &self,
        tree: u64,
        lo: &Key,
        hi: &Key,
    ) -> Result<Option<(Key, Vec<u8>)>> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        self.first_in_root(mapped, root, lo, hi)
    }

    /// Borrow the first item with `lo <= key < hi` without copying its value.
    pub(crate) fn first_in_with_shared<R>(
        &self,
        tree: u64,
        lo: &Key,
        hi: &Key,
        f: impl FnOnce(Option<(&Key, &[u8])>) -> Result<R>,
    ) -> Result<R> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(1);
        let mut k = *lo;
        let mut f = Some(f);
        loop {
            enum Step<R> {
                Done(R),
                Next(Option<Key>),
            }
            let step = self.find_leaf(mapped, root, &k, |n| {
                let Body::Leaf(v) = &n.body else {
                    return Err(NxfsError::Corrupted);
                };
                let i = match v.binary_search_by(|(x, _)| x.cmp(&k)) {
                    Ok(i) | Err(i) => i,
                };
                if let Some((fk, fv)) = v.get(i) {
                    let f = f.take().ok_or(NxfsError::Invalid)?;
                    let hit = (fk < hi).then_some((fk, fv.as_slice()));
                    Ok(Step::Done(f(hit)?))
                } else {
                    Ok(Step::Next(n.high.filter(|h| h < hi)))
                }
            })?;
            match step {
                Step::Done(r) => return Ok(r),
                Step::Next(Some(h)) => k = h,
                Step::Next(None) => {
                    let f = f.take().ok_or(NxfsError::Invalid)?;
                    return f(None);
                }
            }
        }
    }

    pub(super) fn first_in_root(
        &self,
        tree: u64,
        root: TreePtr,
        lo: &Key,
        hi: &Key,
    ) -> Result<Option<(Key, Vec<u8>)>> {
        #[cfg(any(test, feature = "test-internals"))]
        count_tree_op(1);
        let mut k = *lo;
        loop {
            let (high, found) = self.find_leaf(tree, root, &k, |n| Self::leaf_seek_ge(n, &k))?;
            if found.is_some() {
                return Ok(found.filter(|(k, _)| k < hi));
            }
            match high {
                Some(h) if h < *hi => k = h,
                _ => return Ok(None),
            }
        }
    }

    /// Last item with key <= `key`.
    pub fn seek_le(&mut self, tree: u64, key: &Key) -> Result<Option<(Key, Vec<u8>)>> {
        let mapped = self.map_tree(tree);
        let root = self.root_of(mapped)?;
        self.seek_le_in(mapped, root, key)
    }

    /// `seek_le` through `&self` (shared readers).
    pub fn seek_le_shared(&self, tree: u64, key: &Key) -> Result<Option<(Key, Vec<u8>)>> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        self.seek_le_in(mapped, root, key)
    }

    /// Borrow the last item with key <= `key` without copying its value.
    pub(crate) fn seek_le_with_shared<R>(
        &self,
        tree: u64,
        key: &Key,
        f: impl FnOnce(Option<(&Key, &[u8])>) -> Result<R>,
    ) -> Result<R> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        let mut k = *key;
        let mut f = Some(f);
        loop {
            enum Step<R> {
                Done(R),
                Prev(Key),
            }
            let step = self.find_leaf(mapped, root, &k, |n| {
                let Body::Leaf(v) = &n.body else {
                    return Err(NxfsError::Corrupted);
                };
                let i = match v.binary_search_by(|(x, _)| x.cmp(&k)) {
                    Ok(i) => Some(i),
                    Err(0) => None,
                    Err(i) => Some(i - 1),
                };
                if let Some(i) = i {
                    let (fk, fv) = v.get(i).ok_or(NxfsError::Corrupted)?;
                    let f = f.take().ok_or(NxfsError::Invalid)?;
                    Ok(Step::Done(f(Some((fk, fv.as_slice())))?))
                } else {
                    Ok(Step::Prev(n.low))
                }
            })?;
            match step {
                Step::Done(r) => return Ok(r),
                Step::Prev(low) => {
                    if low == Key::MIN {
                        let f = f.take().ok_or(NxfsError::Invalid)?;
                        return f(None);
                    }
                    k = prev_key(low).ok_or(NxfsError::Corrupted)?;
                }
            }
        }
    }

    pub(super) fn seek_le_in(
        &self,
        tree: u64,
        root: TreePtr,
        key: &Key,
    ) -> Result<Option<(Key, Vec<u8>)>> {
        let mut k = *key;
        loop {
            let (low, found) = self.find_leaf(tree, root, &k, |n| Self::leaf_seek_le(n, &k))?;
            if let Some(item) = found {
                return Ok(Some(item));
            }
            if low == Key::MIN {
                return Ok(None);
            }
            // Step into the previous leaf: largest key below `low`.
            k = prev_key(low).ok_or(NxfsError::Corrupted)?;
        }
    }

    /// Visit items with `lo <= key < hi` without cloning their values.
    /// The visitor returns `false` to stop early.
    #[cfg_attr(not(test), allow(dead_code))] // readers use range_visit_shared
    pub(crate) fn range_visit(
        &mut self,
        tree: u64,
        lo: Key,
        hi: Key,
        limit: usize,
        visit: impl FnMut(&Key, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let mapped = self.map_tree(tree);
        let root = self.root_of(mapped)?;
        self.range_visit_in(mapped, root, lo, hi, limit, visit)
    }

    /// `range_visit` through `&self` (shared readers).
    pub(crate) fn range_visit_shared(
        &self,
        tree: u64,
        lo: Key,
        hi: Key,
        limit: usize,
        visit: impl FnMut(&Key, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        self.range_visit_in(mapped, root, lo, hi, limit, visit)
    }

    fn range_visit_in(
        &self,
        tree: u64,
        root: TreePtr,
        lo: Key,
        hi: Key,
        limit: usize,
        mut visit: impl FnMut(&Key, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let mut k = lo;
        let mut count = 0usize;
        while count < limit {
            let (high, at_hi, stopped) = self.find_leaf(tree, root, &k, |node| {
                Self::leaf_range_visit(node, &k, hi, limit, &mut count, &mut visit)
            })?;
            if count == limit || at_hi || stopped || high.is_none_or(|next| next >= hi) {
                break;
            }
            let next = high.ok_or(NxfsError::Corrupted)?;
            if next <= k {
                return Err(NxfsError::Corrupted);
            }
            k = next;
        }
        Ok(())
    }

    /// All items with `lo <= key < hi` (bounded by `limit`).
    pub fn range(
        &mut self,
        tree: u64,
        lo: Key,
        hi: Key,
        limit: usize,
    ) -> Result<Vec<(Key, Vec<u8>)>> {
        let mapped = self.map_tree(tree);
        let root = self.root_of(mapped)?;
        self.range_in(mapped, root, lo, hi, limit)
    }

    /// `range` through `&self` (shared readers).
    pub fn range_shared(
        &self,
        tree: u64,
        lo: Key,
        hi: Key,
        limit: usize,
    ) -> Result<Vec<(Key, Vec<u8>)>> {
        let mapped = self.map_tree(tree);
        let (root, _) = self.root_ptr(mapped)?;
        self.range_in(mapped, root, lo, hi, limit)
    }

    fn range_in(
        &self,
        tree: u64,
        root: TreePtr,
        lo: Key,
        hi: Key,
        limit: usize,
    ) -> Result<Vec<(Key, Vec<u8>)>> {
        let mut out = Vec::new();
        out.try_reserve(limit.min(256)).map_err(|_| no_mem())?;
        let mut k = lo;
        while out.len() < limit {
            let rem = limit - out.len();
            let (high, at_hi, chunk) = self.find_leaf(tree, root, &k, |node| {
                Self::leaf_range_chunk(node, &k, hi, rem)
            })?;
            for item in chunk {
                try_push(&mut out, item)?;
            }
            if out.len() == limit || at_hi || high.is_none_or(|next| next >= hi) {
                break;
            }
            // A damaged tree can make the search go backwards; never loop
            // (unbounded growth of `out`).
            let next = high.ok_or(NxfsError::Corrupted)?;
            if next <= k {
                return Err(NxfsError::Corrupted);
            }
            k = next;
        }
        Ok(out)
    }
}
