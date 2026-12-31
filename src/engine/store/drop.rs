// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Giving back the tree of a plain subvolume that is being deleted (FORMAT 7.5).

use super::node_io::child_index;
use super::*;
use crate::format::items::subvol::{Cursor, State, SubvolRef};

/// What a walk has to look at in one tree.
pub(super) enum Rest {
    /// Its root and, if it is being deleted, where the deletion goes on.
    From(Expect, Option<Cursor>),
    /// Nothing: the tree is gone, the items about it in the root tree are not yet.
    Nothing,
}

/// Whether nothing of the node behind `exp` is given back, if the deletion has come to `at`.
pub(super) fn is_whole(exp: &Expect, at: &Cursor) -> bool {
    (at.level, at.index) == (0, 0) && at.key <= exp.low
}

/// Take out of `n` what the deletion has given back already: it may be something
/// else now. `n` lies on the path to the cursor.
pub(super) fn cut_before(n: &mut Node, at: &Cursor) -> Result<()> {
    if at.level > n.level {
        // Only the node itself is left.
        match &mut n.body {
            Body::Leaf(items) => items.clear(),
            Body::Internal(children) => children.clear(),
        }
        return Ok(());
    }
    let i = child_index(n, &at.key);
    match &mut n.body {
        Body::Internal(children) => drop(children.drain(..i)),
        Body::Leaf(items) => {
            items.retain(|(k, _)| *k >= at.key);
            if let Some((k, v)) = items.first_mut()
                && (*k, k.ty) == (at.key, T_XATTR)
                && at.index > 0
            {
                *v = super::super::fs::without_runs(v, at.index.into())?;
            }
        }
    }
    Ok(())
}

/// Take out the items that cannot be decoded. `later`: not those that this version
/// does not know.
pub(super) fn keep_readable(n: &mut Node, later: bool) -> Result<()> {
    let Body::Leaf(items) = &mut n.body else {
        return Ok(());
    };
    let mut r = Ok(());
    items.retain(|(k, v)| match super::super::fs::leaf_data_refs(k, v) {
        Err(NxfsError::NoMem) => {
            r = Err(NxfsError::NoMem);
            true
        }
        Err(NxfsError::NotSupported) => later,
        refs => refs.is_ok(),
    });
    r
}

impl<D: BlockDevice> Store<D> {
    /// What is there of `tree`.
    pub(super) fn rest_of(&mut self, tree: u64) -> Result<Rest> {
        if has_subvol_item(tree) {
            let key = Key::new(tree, T_SUBVOL, 0);
            let cursor = self.get_with_shared(ROOT_TREE, &key, |v| {
                let Some(v) = v else { return Ok(None) };
                let v = self.subvol_view(tree, v)?;
                let sv = SubvolRef::parse(&v)?;
                let plain = sv.flags() & super::super::fs::SUBVOL_F_ENCRYPTED == 0;
                let (nothing, begin) = (sv.tree().0.is_none(), Cursor::BEGIN);
                let at = match sv.plain_state() {
                    Some(State::Living) => None,
                    Some(State::Deleted) => Some(sv.cursor()),
                    // (One that was cut off is only there to be deleted: REPAIR 2.)
                    Some(State::Receiving) => Some(begin),
                    // (Nobody can tell. What a deletion has given back is not there.)
                    None => Some(sv.cursor()).filter(|at| nothing || *at != begin),
                };
                Ok(at.filter(|_| plain).map(|at| (sv.tree().0, at)))
            })?;
            match cursor {
                Some((root, _)) if root.is_none() => return Ok(Rest::Nothing),
                Some((root, at)) => {
                    let root = match self.root_ptr(tree) {
                        // (Its flags and its state do not agree.)
                        Err(NxfsError::Corrupted) => root,
                        r => r?.0,
                    };
                    return Ok(Rest::From(self.root_expect_for(tree, root)?, Some(at)));
                }
                None => {}
            }
        }
        let root = self.root_of(tree)?;
        Ok(Rest::From(self.root_expect_for(tree, root)?, None))
    }

    /// Whether `tree` has a node at all.
    pub(crate) fn has_tree(&mut self, tree: u64) -> Result<bool> {
        Ok(!matches!(self.rest_of(tree)?, Rest::Nothing))
    }

    /// Whether `tree` is only there to be deleted: a walk leaves out what is gone or
    /// cannot be read.
    pub(crate) fn is_going(&mut self, tree: u64) -> bool {
        matches!(self.rest_of(tree), Ok(Rest::From(_, Some(_))))
    }

    /// Whether a deletion has given back a part of `tree` and not all.
    pub(crate) fn is_partly_gone(&mut self, tree: u64) -> bool {
        matches!(self.rest_of(tree), Ok(Rest::From(_, Some(at))) if at != Cursor::BEGIN)
    }

    /// The items of subvolume `tree`, in order; of one that is being deleted those
    /// that are left.
    pub(crate) fn items_left(&mut self, tree: u64) -> Result<Vec<(Key, Vec<u8>)>> {
        let mut all = Vec::new();
        self.walk(tree, &mut |_, n| {
            if let Body::Leaf(items) = &n.body {
                all.extend(items.iter().cloned());
            }
            Ok(())
        })?;
        sort::sort_by_key(&mut all, |(k, _)| *k);
        Ok(all)
    }

    /// Give back the next nodes and data of subvolume `id`, which is being
    /// deleted: from left to right, children before their node, at most `limit` of
    /// them. The nodes are only read. `true`: nothing is left. Else `at` says where
    /// it goes on.
    ///
    /// What is damaged, or does not fit its extent item, is passed over; its blocks
    /// stay as a leak, which repair frees.
    #[inline(never)]
    pub(crate) fn drop_nodes(
        &mut self,
        id: u64,
        root: TreePtr,
        at: &mut Cursor,
        limit: usize,
    ) -> Result<bool> {
        let r = self.drop_nodes_inner(id, root, at, limit);
        self.poison_on(r)
    }

    fn drop_nodes_inner(
        &mut self,
        id: u64,
        root: TreePtr,
        at: &mut Cursor,
        limit: usize,
    ) -> Result<bool> {
        let mut budget = self.commit_budget();
        let mut path: Vec<(Expect, HeldNode)> = Vec::new();
        let mut child = Some(self.root_expect_for(id, root)?);
        let mut done = 0;
        loop {
            if done >= limit || done >= COMMIT_MIN_FREES && self.commit_is_full(&mut budget)? {
                return Ok(false);
            }
            if !self.may(Class::Freeing, &Cost::DROP) {
                return match done {
                    0 => Err(NxfsError::NoSpace),
                    _ => Ok(false),
                };
            }
            if let Some(exp) = child.take() {
                if let Some(n) = self.enter_dropped(&exp, at)? {
                    path.push((exp, n));
                } else {
                    done += 1;
                    let Some((above, n)) = path.last() else {
                        return Ok(true);
                    };
                    *at = behind_child(above, n, &at.key);
                }
                continue;
            }
            let Some((exp, n)) = path.last() else {
                return Err(NxfsError::Invalid);
            };
            if at.level > n.level {
                // Everything that it holds is given back.
                self.free_blocks(exp.block, 1)?;
                done += 1;
                path.pop();
                let Some((above, n)) = path.last() else {
                    return Ok(true);
                };
                *at = behind_child(above, n, &at.key);
                continue;
            }
            let Body::Leaf(items) = &n.body else {
                child = Some(Self::child_expect(n, child_index(n, &at.key))?);
                continue;
            };
            let next = items.partition_point(|(k, _)| *k < at.key);
            let Some((k, v)) = items.get(next) else {
                *at = only_node(exp, n);
                continue;
            };
            let from = if *k == at.key { at.index } else { 0 };
            // (An item that cannot be decoded names nothing.)
            let refs = but_no_mem(super::super::fs::leaf_data_refs(k, v))?.unwrap_or_default();
            let m = refs.get(usize::from(from));
            // An item is passed with the last thing that it names: only an item
            // with several can be the one where the cursor stands with an index.
            *at = if refs.len() > usize::from(from) + 1 {
                Cursor {
                    key: *k,
                    level: 0,
                    index: from + 1,
                }
            } else {
                match items.get(next + 1) {
                    Some((k, _)) => Cursor {
                        key: *k,
                        ..Cursor::BEGIN
                    },
                    None => only_node(exp, n),
                }
            };
            if let Some(m) = m {
                done += 1;
                self.drop_mapping(m)?;
            }
        }
    }

    /// Look at the node that `exp` means. `None`: there is nothing more to do with
    /// it or below it. Else what it holds comes first.
    fn enter_dropped(&mut self, exp: &Expect, at: &Cursor) -> Result<Option<HeldNode>> {
        let Some(references) = self.node_references(exp)? else {
            return Ok(None);
        };
        if references > 1 {
            // A snapshot has it as well, and with it everything below.
            self.add_ref(exp.block, -1)?;
            return Ok(None);
        }
        if at.level == exp.level + 1 {
            self.free_blocks(exp.block, 1)?;
            return Ok(None);
        }
        match self.load_held(exp) {
            Ok(n) => Ok(Some(n)),
            // (Not if a copy could not be read: that is `Io`.)
            Err(NxfsError::Corrupted) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The reference count of the node behind `exp`; `None` if its extent item is
    /// not one of this node: then nobody knows which of the two is wrong.
    fn node_references(&mut self, exp: &Expect) -> Result<Option<u64>> {
        let Some((k, v)) = unless_wrong(self.extent_containing(exp.block))? else {
            return Ok(None);
        };
        let Some(item) = unless_wrong(ExtentItem::decode(&k, &v))? else {
            return Ok(None);
        };
        let its = (k.objectid, k.offset) == (exp.block, 1)
            && item.is_node()
            && matches!(item.backref, BackRef::Meta { level, .. } if level == exp.level)
            && (item.generation, item.crc) == (exp.generation, exp.crc);
        if !its {
            return Ok(None);
        }
        Ok(unless_wrong(self.extent_info(exp.block))?.map(|(_, _, n)| n))
    }

    /// Take away the reference of one mapping of a plain subvolume.
    pub(crate) fn drop_mapping(&mut self, m: &Mapping) -> Result<()> {
        let Some((start, len, references)) = unless_wrong(self.mapped_extent(m, None))? else {
            return Ok(());
        };
        if references > 1 {
            return self.add_ref(m.start, -1);
        }
        self.csum_clear(start, len)?;
        self.free_blocks(start, len)
    }
}

/// `None` for what is damaged or not there.
fn unless_wrong<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(NxfsError::Corrupted | NxfsError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Everything in `n` is given back.
fn only_node(exp: &Expect, n: &Node) -> Cursor {
    Cursor {
        key: exp.low,
        level: n.level + 1,
        index: 0,
    }
}

/// Where it goes on in `n` behind the child that has `key`.
fn behind_child(exp: &Expect, n: &Node, key: &Key) -> Cursor {
    let i = child_index(n, key);
    match &n.body {
        Body::Internal(children) if i + 1 < children.len() => Cursor {
            key: children[i + 1].0,
            ..Cursor::BEGIN
        },
        _ => only_node(exp, n),
    }
}
