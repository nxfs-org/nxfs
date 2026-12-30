// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::inner::name_children;
use super::*;
use crate::format::END_SUBVOL;
use crate::format::ptr::Ptr40;
use crate::format::registry::NODE_PLAIN;

/// The node of a subvolume that this extent item stands for, as if it were a plain one, and
/// its owner.
fn node_of_subvolume(k: &Key, v: &[u8]) -> Result<Option<(TreePtr, u64)>> {
    let item = match k.ty {
        T_EXTENT => but_no_mem(ExtentItem::decode(k, v))?,
        _ => None,
    };
    Ok(item.and_then(|item| match item.backref {
        BackRef::Meta { owner, level } if (FIRST_SUBVOL..END_SUBVOL).contains(&owner) => {
            let ptr = TreePtr::open(k.objectid, item.generation, level, NODE_PLAIN);
            let crc = item.crc;
            Some((TreePtr { crc, ..ptr }, owner))
        }
        _ => None,
    }))
}

impl<D: BlockDevice> Volume<D> {
    /// Subvolumes whose fields do not agree about their state or whether they
    /// are encrypted: find out what they are, so that all steps see the right
    /// trees (REPAIR 2; 3, step 1). Nothing is written yet: `correct_subvols`.
    /// One of which nobody can tell is a tree that cannot be read.
    #[inline(never)]
    pub(super) fn judge_subvols(&mut self, off: &mut OffLimits, log: &mut RepairLog) -> Result<()> {
        self.find_right_roots()?;
        let mut found = BTreeMap::new();
        let from = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
        for (k, v) in self.store.range(ROOT_TREE, from, Key::MAX, usize::MAX)? {
            let id = k.objectid;
            if !is_subvol_key(&k) {
                continue;
            }
            let v = self.store.subvol_view(id, &v)?.into_owned();
            if but_no_mem(SubvolItem::validate(&v, id, false))?.is_some() {
                continue;
            }
            let read = SubvolRef::parse(&v).is_ok();
            let judged = match read {
                true => self.judge_subvol(id, &v)?,
                false => None,
            };
            let judged = judged.filter(|status| {
                let mut new = v.clone();
                status.write(&mut new, id).is_ok() && SubvolItem::validate(&new, id, false).is_ok()
            });
            if judged.is_none() {
                off.kept.insert(id);
                log.refused.push(format!(
                    "subvolume {id}: {}: left alone, and no leaked space that may be its is freed. {}--drop-tree={id} gives it up",
                    match read {
                        true => "its state, its marks of encryption and its root pointer contradict each other, and nothing tells which is right",
                        false => "its item cannot be read",
                    },
                    if read { "A repair with its key may tell, it can be deleted, or " } else { "" },
                ));
            }
            found.insert(id, judged);
        }
        self.store.seen_through = found;
        Ok(())
    }

    /// Root pointers that lead to nothing because one of their fields is wrong. The
    /// extent item of a node names the same block, generation, CRC and level: if the
    /// others agree with it, and the node is there and right, that is the root.
    #[inline(never)]
    fn find_right_roots(&mut self) -> Result<()> {
        let mut wrong: Vec<(u64, Vec<u8>, TreePtr)> = Vec::new();
        let from = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
        for (k, v) in self.store.range(ROOT_TREE, from, Key::MAX, usize::MAX)? {
            if !is_subvol_key(&k) {
                continue;
            }
            let Some(root) = SubvolRef::parse(&v).ok().map(|s| s.tree().0) else {
                continue;
            };
            // (A deletion makes all of it 0.)
            let root_is_there = |v: &[u8]| self.store.kind_of_root(k.objectid, v);
            if root != TreePtr::NONE && but_no_mem(root_is_there(&v))?.flatten().is_none() {
                try_push(&mut wrong, (k.objectid, v, root))?;
            }
        }
        if wrong.is_empty() {
            return Ok(());
        }
        let mut found: Vec<(usize, TreePtr)> = Vec::new();
        let r = self
            .store
            .range_visit(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                let Some((ptr, _)) = node_of_subvolume(k, v)? else {
                    return Ok(true);
                };
                for (i, (_, _, old)) in wrong.iter().enumerate() {
                    let same = [
                        old.block == ptr.block,
                        old.generation == ptr.generation,
                        old.crc == ptr.crc,
                        old.level == ptr.level,
                    ];
                    if same.iter().filter(|s| **s).count() == 3 {
                        let (block, generation) = (ptr.block, ptr.generation);
                        let right = TreePtr {
                            block,
                            generation,
                            crc: ptr.crc,
                            level: ptr.level,
                            ..*old
                        };
                        try_push(&mut found, (i, right))?;
                    }
                }
                Ok(true)
            });
        // (With a damaged extent tree repair does not go on.)
        unless_damaged(r)?;
        for (i, mut root) in found {
            let (id, item, _) = &mut wrong[i];
            SubvolMut::over(item)?.set_tree(Ptr40(root));
            if let Some(kind) = but_no_mem(self.store.kind_of_root(*id, item))?.flatten() {
                root.kind = kind;
                self.store.right_roots.insert(*id, root);
            }
        }
        Ok(())
    }

    /// Nothing leads to the root of a damaged plain subvolume, not even its children, but
    /// there is a node that can have been its root, and that nothing names. Salvage would
    /// make it empty, and free all that hangs on this node. So it is left alone. `true`:
    /// there was one.
    #[inline(never)]
    pub(super) fn keep_hidden_roots(
        &mut self,
        off: &mut OffLimits,
        log: &mut RepairLog,
    ) -> Result<bool> {
        let mut without = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            let not = SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_F_ENCRYPTED;
            if flags & not != 0 || off.contains(id) || !off.odd.damaged.contains(&id) {
                continue;
            }
            let item = self.store.get(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))?;
            let item = item.ok_or(NxfsError::Corrupted)?;
            let item = self.store.subvol_view(id, &item)?.into_owned();
            if unless_damaged(self.store.kind_of_root(id, &item))?
                .flatten()
                .is_none()
            {
                without.push(id);
            }
        }
        if without.is_empty() {
            return Ok(false);
        }
        let mut named = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for t in self.repair_trees(off)? {
            if t < FIRST_SUBVOL || without.contains(&t) {
                continue;
            }
            named
                .entry(self.store.root_ptr_shared(t)?.block)
                .or_insert((1, 0));
            let stop = Cell::new(None);
            self.store.walk_shared_resilient(
                t,
                &mut seen,
                &mut |_, n, first| {
                    if first {
                        name_children(n, &mut named);
                    }
                    stop.get().map_or(Ok(()), Err)
                },
                &mut |_, e| match e {
                    NxfsError::Corrupted => {}
                    e => stop.set(Some(e)),
                },
            )?;
            if let Some(e) = stop.get() {
                return Err(e);
            }
        }
        let mut nodes = Vec::new();
        self.store
            .range_visit(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                if let Some(node) = node_of_subvolume(k, v)?
                    && !named.contains_key(&node.0.block)
                {
                    try_push(&mut nodes, node)?;
                }
                Ok(true)
            })?;
        let mut any = false;
        for id in without {
            let (from, more) = self.ancestors(id)?;
            for (ptr, owner) in &nodes {
                if !more && !from.contains_key(owner) {
                    continue;
                }
                let node = self.store.node_without_parent(*owner, *ptr)?;
                if node.is_none_or(|n| n.low != Key::MIN || n.high.is_some()) {
                    continue;
                }
                log.refused.push(format!(
                    "subvolume {id}: its root pointer leads to nothing, and node {} (level {}, generation {}), which nothing names, may be its root: left alone, and no leaked space that may be its is freed. Deleting it gives it up",
                    ptr.block, ptr.level, ptr.generation
                ));
                off.kept.insert(id);
                self.store.seen_through.insert(id, None);
                any = true;
                break;
            }
        }
        Ok(any)
    }

    fn judge_subvol(&mut self, id: u64, item: &[u8]) -> Result<Option<Status>> {
        // (A deletion begins with the root pointer 0.)
        if self.store.key_proves_root(id, item)? {
            return Ok(Some(Status {
                state: State::Living,
                encrypted: true,
            }));
        }
        let key_items = self.has_key_items(id)?;
        let sv = SubvolRef::parse(item)?;
        let root = sv.tree().0;
        // What the root node is, if it can be read; else what the pointer says.
        let (kind, proved) = match root.is_none() {
            true => (0, false),
            false => match unless_damaged(self.store.kind_of_root(id, item))?.flatten() {
                Some(kind) => (kind, true),
                None => (root.kind, false),
            },
        };
        let marks = sv.encryption_marks() + usize::from(key_items);
        let encrypted = match kind {
            NODE_ENCRYPTED => true,
            // One sign alone is a wrong bit.
            NODE_PLAIN if proved => marks > 1,
            _ => marks > 0,
        };
        let deleted = sv.has(SUBVOL_DELETING);
        let state = if encrypted {
            let deleted = (deleted, sv.state() == STATE_DELETED);
            let marked = sv.has(SUBVOL_F_ENCRYPTED) && sv.crypt_root() == id;
            match (root.is_none(), deleted) {
                (true, (true, _) | (_, true)) => State::Deleted,
                (true, _) | (_, (true, true)) => return Ok(None),
                _ if kind == NODE_ENCRYPTED && (marked || key_items) => State::Living,
                _ => return Ok(None),
            }
        } else {
            match sv.plain_state() {
                Some(state) => state,
                None => return Ok(None),
            }
        };
        Ok(Some(Status { state, encrypted }))
    }

    /// Write what `judge_subvols` found (REPAIR 3, step 5).
    pub(super) fn correct_subvols(&mut self, log: &mut RepairLog) -> Result<()> {
        let seen = self.store.seen_through.iter();
        let wrong: Vec<(u64, Status)> = seen.filter_map(|(&id, s)| Some((id, (*s)?))).collect();
        if wrong.is_empty() && self.store.right_roots.is_empty() {
            return Ok(());
        }
        let roots = self.store.right_roots.clone();
        self.txn_now(Class::Freeing, |v| {
            for (id, root) in &roots {
                let key = Key::new(*id, T_SUBVOL, 0);
                let item = v.store.get(ROOT_TREE, &key)?;
                let mut item = item.ok_or(NxfsError::Corrupted)?;
                SubvolMut::over(&mut item)?.set_tree(Ptr40(*root));
                v.store.insert(ROOT_TREE, key, &item)?;
            }
            for (id, status) in &wrong {
                let key = Key::new(*id, T_SUBVOL, 0);
                let item = v.store.get(ROOT_TREE, &key)?;
                let mut item = item.ok_or(NxfsError::Corrupted)?;
                status.write(&mut item, *id)?;
                v.store.insert(ROOT_TREE, key, &item)?;
            }
            Ok(())
        })?;
        self.store.seen_through.retain(|_, s| s.is_none());
        self.store.right_roots.clear();
        for (id, root) in roots {
            log.actions.push(format!(
                "subvolume {id}: a field of its root pointer was wrong; its root is node {} (level {}), as the extent item, the checksum and the node itself say: corrected",
                root.block, root.level
            ));
        }
        for (id, status) in wrong {
            log.actions.push(format!(
                "subvolume {id}: its fields contradicted each other; corrected: {}, {}",
                match status.encrypted {
                    true => "encrypted",
                    false => "not encrypted",
                },
                match status.state {
                    State::Living => "in use",
                    State::Deleted => "being deleted",
                    State::Receiving => "an incomplete receive",
                }
            ));
        }
        Ok(())
    }

    /// The item of an encrypted subvolume shows nothing of its inside (REPAIR 3, step 5).
    pub(super) fn close_subvols(&mut self, log: &mut RepairLog) -> Result<()> {
        let mut open = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            let key = Key::new(id, T_SUBVOL, 0);
            let Some(mut item) = self.store.get(ROOT_TREE, &key)? else {
                continue;
            };
            // (One whose fields do not agree is not touched.)
            if flags & SUBVOL_F_ENCRYPTED == 0
                || but_no_mem(SubvolItem::validate(&item, id, false))?.is_none()
            {
                continue;
            }
            let old = item.clone();
            let state = match flags & SUBVOL_DELETING {
                0 => State::Living,
                _ => State::Deleted,
            };
            let encrypted = true;
            Status { state, encrypted }.write(&mut item, id)?;
            if item != old {
                open.push((key, item));
            }
        }
        if open.is_empty() {
            return Ok(());
        }
        self.txn_now(Class::Freeing, |v| {
            for (key, item) in &open {
                v.store.insert(ROOT_TREE, *key, item)?;
            }
            Ok(())
        })?;
        for (key, _) in open {
            log.actions.push(format!(
                "subvolume {}: it is encrypted, and its item showed something of its inside: taken away",
                key.objectid
            ));
        }
        Ok(())
    }

    /// Flag 5 goes from each subvolume that a small reader may not be able to read (REPAIR
    /// 3, step 9). The files stay as they are.
    pub(super) fn repair_basic(&mut self, off: &OffLimits, log: &mut RepairLog) -> Result<()> {
        let used = self.store.committed.incompat;
        let not_local = (0..crate::format::registry::FIRST_LOCAL_BIT).any(|b| used.has(b));
        for (id, flags) in self.subvol_entries()? {
            if flags & SUBVOL_BASIC == 0 || flags & SUBVOL_DELETING != 0 {
                continue;
            }
            let why = if flags & SUBVOL_F_ENCRYPTED != 0 {
                "it is encrypted"
            } else if not_local {
                "the volume has a feature that keeps a small reader from it"
            } else if !off.contains(id) && self.has_compressed_data(id)? {
                "there is compressed data in it"
            } else {
                continue;
            };
            self.txn_now(Class::Freeing, |v| {
                v.edit_subvol(id, |sv| sv.flags &= !SUBVOL_BASIC)
            })?;
            if id == self.store.selected() {
                self.sv_basic = false;
            }
            log.actions.push(format!(
                "subvolume {id} is no basic one any more, as {why}. Its files are as they were"
            ));
        }
        Ok(())
    }

    fn has_compressed_data(&mut self, id: u64) -> Result<bool> {
        let mut found = false;
        self.store
            .range_visit(id, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                found = k.ty == T_EXTENT_DATA
                    && but_no_mem(FileExtent::decode(v))?.is_some_and(|e| e.compression != 0);
                Ok(!found)
            })?;
        Ok(found)
    }
}
