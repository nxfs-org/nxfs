// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// A check that ended early must not look like a whole one.
const NOT_ALL: &str = "names, files and data were not checked, because the trees are not in order: repair the volume and check it again";

/// A path with more folders is not shown.
const MAX_SHOWN_DEPTH: usize = 1 << 16;

/// Of a longer path, only the end is shown, where little memory may be used.
const MAX_SHOWN_PATH: usize = 4096;

impl<D: BlockDevice> Volume<D> {
    /// Full check: structure + space (`fsck::check`) and namespace.
    pub fn check(&mut self) -> Report {
        self.check_with(&super::super::fsck::CheckOptions::default())
    }

    /// Check with explicit options (REPAIR 2: verification
    /// window size).
    pub fn check_with(&mut self, opts: &super::super::fsck::CheckOptions) -> Report {
        let before = no_mem_count();
        let mut r = self.check_inner(opts);
        if no_mem_count() != before {
            r.not_complete();
        }
        r
    }

    /// Begin a read-only online metadata check of the currently committed
    /// generation (`G0`). Does not commit or write to disk.
    pub fn check_online_begin(
        &mut self,
        opts: &super::super::fsck::CheckOptions,
    ) -> Result<super::super::fsck_online::OnlineCheckCursor> {
        super::super::fsck_online::begin_online_check(&mut self.store, opts)
    }

    /// Advance an online metadata check by at most `node_budget` node loads.
    /// Takes `&self` so callers may hold a shared read lock.
    /// Returns `Ok(true)` once finished.
    pub fn check_online_step(
        &self,
        cursor: &mut super::super::fsck_online::OnlineCheckCursor,
        node_budget: usize,
    ) -> Result<bool> {
        super::super::fsck_online::step_online_check(&self.store, cursor, node_budget)
    }

    /// Release the online-check pin and return the final report.
    pub fn check_online_end(
        &mut self,
        cursor: super::super::fsck_online::OnlineCheckCursor,
    ) -> Report {
        super::super::fsck_online::end_online_check(&mut self.store, cursor)
    }

    /// Whether an online metadata check currently holds a pin on this volume.
    #[cfg(any(test, feature = "fuse"))]
    pub fn has_check_pin(&self) -> bool {
        self.store.has_check_pin()
    }

    #[inline(never)]
    fn check_inner(&mut self, opts: &super::super::fsck::CheckOptions) -> Report {
        let mut r = super::super::fsck::check_with(&mut self.store, opts);
        if r.no_memory {
            return r; // more would only be guessed
        }
        self.report_damaged_fs_objects(&mut r);
        if !r.can_go_on() || self.store.in_txn() {
            r.notes.push(NOT_ALL.into());
            self.check_newest(&mut r);
            return r;
        }
        // Every subvolume: namespace checks (mappings only for one being
        // deleted or received), then one data pass over the mappings of all
        // of them.
        let orig = self.store.selected();
        let mut agg = DataAgg::default();
        let subvols = match self.subvol_entries() {
            Ok(v) => v,
            Err(e) => {
                r.bad(format!("subvolume list unreadable: {e:?}"));
                r.notes.push(NOT_ALL.into());
                self.check_newest(&mut r);
                return r;
            }
        };
        self.check_last_snapshots(&subvols, &mut r);
        let mut locked_enc: BTreeSet<u64> = BTreeSet::new();
        let mut unlocked_enc: BTreeSet<u64> = BTreeSet::new();
        let used = self.store.committed.incompat;
        let not_local = (0..crate::format::registry::FIRST_LOCAL_BIT).any(|b| used.has(b));
        for &(id, flags) in &subvols {
            if flags & SUBVOL_BASIC != 0 && not_local {
                r.bad(format!(
                    "subvolume {id} is a basic one, and the volume has a feature that keeps a small reader from it"
                ));
            }
            let encrypted = flags & SUBVOL_F_ENCRYPTED != 0;
            let deleting = flags & SUBVOL_DELETING != 0;
            if deleting {
                r.pending
                    .push(format!("subvolume {id}: subvolume drop in progress"));
                // Of an encrypted one, `offset` is the first that had to stay.
                if encrypted
                    && let Ok(sv) = self.subvol_item(id)
                    && sv.cursor.key.offset != 0
                {
                    r.bad(format!(
                        "subvolume {id}: being deleted, but what stands at block {} is not its node, or cannot be read: only repair can finish it",
                        sv.cursor.key.offset
                    ));
                }
            }
            if encrypted && (deleting || !self.store.is_root_unlocked(id)) {
                locked_enc.insert(id);
                if !deleting && flags & SUBVOL_WORK != 0 {
                    r.pending
                        .push(format!("subvolume {id}: unfinished work, but it is locked"));
                }
                // Locked (or deleting) encrypted subvolume contents are not
                // checked without a key (fsck::check_with already recorded
                // the note for live locked roots).
                continue;
            }
            if encrypted {
                unlocked_enc.insert(id);
            }
            if deleting && self.has_no_tree(id) == Ok(true) {
                continue;
            }
            let receiving = flags & SUBVOL_RECEIVING != 0;
            if receiving {
                r.pending
                    .push(format!("subvolume {id}: incomplete receive"));
            }
            if self.store.select_subvol(id).is_err() {
                r.bad(format!("subvolume {id}: cannot select"));
                continue;
            }
            let foreign = SubvolRef::understood(flags).err().filter(|_| r.explained);
            let mappings_only = deleting || receiving || foreign.is_some();
            if let Some(why) = foreign {
                r.odd_user(format!("subvolume {id}"), why);
            }
            if let Err(e) = self.check_namespace(&mut r, &mut agg, mappings_only) {
                r.bad(format!("subvolume {id}: namespace walk failed: {e:?}"));
            }
        }
        let _ = self.store.select_subvol(orig);
        // A data extent's refcount is the number of mapping items in the
        // distinct leaves that reference it (a leaf shared by snapshots
        // holds its references once): count them with a shared-aware walk.
        let mut seen = super::super::store::BlockBits::default();
        let mut leaf_starts: Vec<u64> = Vec::new();
        // (Those of which a part is given back last, like in `fsck::tree_ids`.)
        let (going, whole): (Vec<_>, Vec<_>) =
            subvols.iter().partition(|s| self.store.is_partly_gone(s.0));
        for &(id, flags) in whole.into_iter().chain(going) {
            let encrypted = flags & SUBVOL_F_ENCRYPTED != 0;
            let deleting = flags & SUBVOL_DELETING != 0;
            if encrypted && (deleting || !self.store.is_root_unlocked(id))
                || deleting && self.has_no_tree(id) == Ok(true)
            {
                continue;
            }
            let res = self.store.walk_shared(id, &mut seen, &mut |_, n, first| {
                if first && let super::super::node::Body::Leaf(items) = &n.body {
                    for (k, v) in items {
                        match leaf_data_refs(k, v) {
                            // (`check_namespace` has said so.)
                            Err(NxfsError::NotSupported) if r.explained => {}
                            refs => leaf_starts.extend(refs?.iter().map(|m| m.start)),
                        }
                    }
                }
                Ok(())
            });
            if let Err(e) = res {
                r.bad(format!("subvolume {id}: walk failed: {e:?}"));
            }
        }
        agg.map_starts = leaf_starts;
        if let Err(e) = self.check_data(&mut r, &mut agg, opts, &locked_enc, &unlocked_enc) {
            r.bad(format!("data pass failed: {e:?}"));
        }
        self.name_damaged_files(&mut r);
        r.sum_up();
        self.check_newest(&mut r);
        r
    }

    /// The state checked may not be the newest one, or that is in doubt.
    /// Last, as a finding in the structure ends the other checks.
    #[inline(never)]
    fn check_newest(&mut self, r: &mut Report) {
        let checked = self.store.generation();
        if let Some(g) = r.fallback_from {
            r.bad(format!(
                "newest commit (generation {g}): its slot cannot be read, or it has damaged trees; the findings are of commit {checked}"
            ));
        }
        if let Some(why) = self.store.first_ring_lost() {
            r.bad(format!("{why}"));
        }
        if let Some(why @ WhyReadOnly::LaterVersion(_)) = self.store.why_read_only() {
            r.notes.push(format!(
                "{why}: this check does not know everything on the volume"
            ));
        }
        let newest = r.fallback_from.unwrap_or(checked);
        if self.store.slot_copies_differ(newest) {
            r.bad(format!(
                "commit slot of generation {newest}: its two copies are valid but differ"
            ));
        } else if r.fallback_from.is_none()
            && self.store.first_ring_lost().is_none()
            && self.store.slot_copy_lost()
        {
            r.bad_apart(format!(
                "commit slot of generation {newest}: one of its two copies is lost (the next mount that may write makes it again)"
            ));
        }
    }

    /// `last_snapshot` tells a write which extents a snapshot can share. If
    /// it is too low, a write into preallocated blocks changes them for the
    /// snapshot as well. Taking a snapshot sets it in both subvolumes.
    #[inline(never)]
    fn check_last_snapshots(&mut self, subvols: &[(u64, u32)], r: &mut Report) {
        let commit_gen = self.store.generation();
        let items: BTreeMap<u64, SubvolItem> = subvols
            .iter()
            .filter_map(|&(id, _)| Some((id, self.subvol_item(id).ok()?)))
            .collect();
        for (&id, sv) in &items {
            if sv.last_snapshot > commit_gen {
                r.bad(format!(
                    "subvolume {id}: last snapshot generation {} is newer than the volume ({commit_gen})",
                    sv.last_snapshot
                ));
            }
            if sv.parent == 0 || sv.flags & SUBVOL_DELETING != 0 {
                continue;
            }
            let parent = items.get(&sv.parent).map(|p| (sv.parent, p));
            for (of, x) in parent.into_iter().chain([(id, sv)]) {
                if x.last_snapshot < sv.parent_generation {
                    r.bad(format!(
                        "subvolume {of}: last snapshot generation {}, but subvolume {id} is a snapshot from generation {}",
                        x.last_snapshot, sv.parent_generation
                    ));
                }
            }
        }
    }

    fn report_damaged_fs_objects(&mut self, report: &mut Report) {
        let mut by_tree: BTreeMap<u64, Vec<_>> = BTreeMap::new();
        for fault in report
            .damaged_nodes
            .iter()
            .filter(|fault| fault.tree >= FIRST_SUBVOL)
            .copied()
        {
            by_tree.entry(fault.tree).or_default().push(fault);
        }
        for (tree, faults) in by_tree {
            let mut affected: Vec<Vec<(u64, u64, Vec<u8>)>> =
                (0..faults.len()).map(|_| Vec::new()).collect();
            let mut totals = alloc::vec![0usize; faults.len()];
            let mut seen = super::super::store::BlockBits::default();
            let _ = self.store.walk_shared_resilient(
                tree,
                &mut seen,
                &mut |_, node, first| {
                    if !first || !node.is_leaf() {
                        return Ok(());
                    }
                    let super::super::node::Body::Leaf(items) = &node.body else {
                        return Ok(());
                    };
                    for (key, value) in items {
                        if key.ty == T_DIR_INDEX
                            && let Ok((child, _, name)) = decode_index(value)
                        {
                            for (i, fault) in faults.iter().enumerate() {
                                let inode_key = Key::new(child, T_INODE, 0);
                                if inode_key >= fault.low
                                    && fault.high.is_none_or(|hi| inode_key < hi)
                                    || lost::may_hold_extents(
                                        child,
                                        &fault.low,
                                        fault.high.as_ref(),
                                    )
                                {
                                    totals[i] += 1;
                                    if affected[i].len() < 64 {
                                        affected[i].push((child, key.objectid, name.clone()));
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                },
                &mut |_, _| {},
            );
            for ((fault, mut items), total) in faults.into_iter().zip(affected).zip(totals) {
                items.sort_unstable_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
                items.dedup_by_key(|item| (item.0, item.1, item.2.clone()));
                let mut reported = BTreeSet::new();
                for (ino, parent, name) in items {
                    if !reported.insert((fault.block, ino)) {
                        continue;
                    }
                    let path = self.resolve_object_path(tree, parent, name, usize::MAX);
                    report.bad(format!(
                        "tree {}: {} node {} affects inode {ino}{}",
                        fault.tree,
                        fault.how,
                        fault.block,
                        path.map_or(alloc::string::String::new(), |p| format!(
                            " ({})",
                            alloc::string::String::from_utf8_lossy(&p)
                        ))
                    ));
                }
                if total > reported.len() {
                    report.bad(format!(
                        "tree {}: {} node {} affects {} more inodes",
                        fault.tree,
                        fault.how,
                        fault.block,
                        total - reported.len()
                    ));
                }
                if total == 0 {
                    report.bad(format!(
                        "tree {}: {} node {} may hide inode keys in {:?}..{:?}",
                        fault.tree, fault.how, fault.block, fault.low, fault.high
                    ));
                }
            }
        }
    }

    /// Name the files whose data is damaged.
    fn name_damaged_files(&mut self, r: &mut Report) {
        for ((subvol, ino), n) in core::mem::take(&mut r.damaged_files) {
            let what = match self.path_of_inode(subvol, ino) {
                Some(p) => alloc::string::String::from_utf8_lossy(&p).into_owned(),
                None => format!("inode {ino}"),
            };
            r.notes.push(format!(
                "damaged file: {what} (subvolume {subvol}, {n} block{})",
                if n == 1 { "" } else { "s" }
            ));
        }
    }

    /// Whether messages may show names of files in subvolume `tree`: those in an
    /// encrypted one stay out of every report, which can end up in a log or in a
    /// mail. (The name of the subvolume itself is not encrypted.)
    pub(super) fn names_are_public(&mut self, tree: u64) -> bool {
        self.subvol_item(tree)
            .is_ok_and(|sv| sv.flags & SUBVOL_F_ENCRYPTED == 0)
    }

    /// A path of inode `ino` of subvolume tree `tree`, for a message. `None`:
    /// none is known, or it is not for others to see.
    pub(in crate::engine) fn path_of_inode(&mut self, tree: u64, ino: u64) -> Option<Vec<u8>> {
        self.path_of_inode_within(tree, ino, usize::MAX)
    }

    /// The same, or "..." and the end of the path, if it is a long one.
    pub(in crate::engine) fn end_of_path_of_inode(
        &mut self,
        tree: u64,
        ino: u64,
    ) -> Option<Vec<u8>> {
        self.path_of_inode_within(tree, ino, MAX_SHOWN_PATH)
    }

    fn path_of_inode_within(&mut self, tree: u64, ino: u64, limit: usize) -> Option<Vec<u8>> {
        if !self.names_are_public(tree) {
            return None;
        }
        if ino == ROOT_INO {
            return Some(b"/".to_vec());
        }
        let from = Key::new(ino, T_INODE_REF, 0);
        let (_, hi) = Key::all_of(ino, T_INODE_EXTREF);
        let (key, value) = self.store.first_in(tree, &from, &hi).ok()??;
        let (parent, name) = match key.ty {
            T_INODE_REF => {
                let refs = decode_refs(&value).ok()?;
                (key.offset, refs.into_iter().map(|(_, name)| name).min()?)
            }
            // (Of many names in one directory only those that had no room are left.)
            T_INODE_EXTREF => {
                let refs = decode_extrefs(&value).ok()?;
                let (parent, _, name) = refs.into_iter().next()?;
                (parent, name)
            }
            _ => return None,
        };
        self.resolve_object_path(tree, parent, name, limit)
    }

    /// Path of `name` in directory `parent` of subvolume tree `tree`, by
    /// point lookups up the `INODE_REF` chain (bounded memory). `None` as in
    /// `path_of_inode`. Of a path with more than `limit` bytes, the end, after "...".
    fn resolve_object_path(
        &mut self,
        tree: u64,
        parent: u64,
        name: Vec<u8>,
        limit: usize,
    ) -> Option<Vec<u8>> {
        if !self.names_are_public(tree) {
            return None;
        }
        let mut len = name.len() + 1;
        let mut components: Vec<Vec<u8>> = alloc::vec![name];
        let mut current = parent;
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_SHOWN_DEPTH {
            if !seen.insert(current) {
                return None;
            }
            if current == ROOT_INO || len > limit {
                let mut path = Vec::with_capacity(len + 3);
                if current != ROOT_INO {
                    path.extend_from_slice(b"...");
                }
                for component in components.iter().rev() {
                    path.push(b'/');
                    path.extend_from_slice(component);
                }
                return Some(path);
            }
            let (lo, hi) = Key::all_of(current, T_INODE_REF);
            let (key, value) = self.store.first_in(tree, &lo, &hi).ok()??;
            let refs = decode_refs(&value).ok()?;
            let (index, name) = refs.iter().min_by(|a, b| a.1.cmp(&b.1))?.clone();
            if index < FIRST_INDEX {
                return None;
            }
            len += name.len() + 1;
            components.push(name);
            current = key.offset;
        }
        None
    }

    /// Change the item of subvolume `id`. Its root pointer stays: the commit
    /// maintains it.
    pub(crate) fn edit_subvol(&mut self, id: u64, f: impl FnOnce(&mut SubvolItem)) -> Result<()> {
        let k = Key::new(id, T_SUBVOL, 0);
        let old = self.store.get(ROOT_TREE, &k)?.ok_or(NxfsError::Corrupted)?;
        let mut sv = self.decode_subvol(id, &old)?;
        f(&mut sv);
        self.store.insert(ROOT_TREE, k, &sv.encode_over(&old)?)
    }

    /// Subvolume ids in the root tree, with their raw flags. An error if one is
    /// damaged: who counts what is in use must know all. (A repair knows those of
    /// which nobody can tell what they are, and leaves them alone.)
    pub(crate) fn subvol_entries(&mut self) -> Result<Vec<(u64, u32)>> {
        let mut out = Vec::new();
        for (k, v) in self.store.range(
            ROOT_TREE,
            Key::new(FIRST_SUBVOL, T_SUBVOL, 0),
            Key::MAX,
            usize::MAX,
        )? {
            let id = k.objectid;
            if is_subvol_key(&k) && self.store.seen_through.get(&id) != Some(&None) {
                match self.decode_subvol(id, &v) {
                    // (Of a later version: `fsck` has said so.)
                    Err(NxfsError::NotSupported) if self.store.later() => {}
                    item => out.push((id, item?.flags)),
                }
            }
        }
        Ok(out)
    }

    /// The same without those that are damaged: nothing is done in them or on
    /// them, and the others need not wait.
    pub(crate) fn sound_subvols(&mut self) -> Result<Vec<(u64, u32)>> {
        let from = Key::new(FIRST_SUBVOL, T_SUBVOL, 0);
        let items = self.store.range(ROOT_TREE, from, Key::MAX, usize::MAX)?;
        let items = items.iter().filter(|(k, _)| is_subvol_key(k));
        Ok(items
            .filter_map(|(k, v)| {
                let id = k.objectid;
                let v = self.store.subvol_view(id, v).ok()?;
                Some((id, SubvolItem::validate(&v, id, self.store.later()).ok()?.1))
            })
            .collect())
    }

    /// Subvolume ids in the root tree, with their deleting flag.
    #[cfg(test)]
    pub(crate) fn subvol_ids(&mut self) -> Result<Vec<(u64, bool)>> {
        Ok(self
            .subvol_entries()?
            .into_iter()
            .map(|(id, flags)| (id, flags & SUBVOL_DELETING != 0))
            .collect())
    }
}
