// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::files::{FilesLog, How};
use super::salvage::Told;
use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Repair the volume (explicit; never implicit on mount). A plain
    /// subvolume must be selected, as it is after a mount (`Invalid`
    /// otherwise). Unlock encrypted subvolumes first to have them repaired
    /// too; one that stays locked is left alone and listed in
    /// [`RepairLog::refused`].
    ///
    /// `NoMem` if memory was short anywhere: what was committed before that is
    /// right, and nothing after it was. Run it again.
    pub fn repair(&mut self, opts: RepairOptions) -> Result<RepairLog> {
        let outer = self.store.watch_memory();
        self.store.begin_repair(true);
        let r = match opts.drop_tree {
            Some(id) => self.drop_tree_and_repair(id, opts),
            None => self.repair_inner(opts),
        };
        self.store.begin_repair(false);
        self.store.end_memory_watch(outer);
        r
    }

    /// Call `f` with each line on what a salvage could not save, before the new tree
    /// takes the place of the old one: after that nobody can find it out again.
    pub fn set_tell_lost(&mut self, f: Option<fn(&str)>) {
        self.tell_lost = f;
    }

    #[inline(never)]
    pub(super) fn repair_inner(&mut self, opts: RepairOptions) -> Result<RepairLog> {
        if self.selected_is_encrypted() {
            return Err(NxfsError::Invalid);
        }
        let mut log = RepairLog::default();
        if self.store.is_read_only() {
            self.go_on_from_second_ring()?;
            log.actions.push(
                "wrote the first ring of commit slots again: commits newer than the one found in the second ring are lost, if there were any"
                    .into(),
            );
        }
        self.commit_batch()?;
        let selected = self.store.selected();
        let mut off = OffLimits::default();
        let res = self.judge_subvols(&mut off, &mut log);
        let res = res.and_then(|()| self.find_off_limits(&mut off, &mut log));
        let mut res = res.and_then(|()| {
            // A root it could not read is off limits.
            self.store.take_unread();
            self.repair_as_there_is_room(opts, &mut off, &mut log)
        });
        self.owners_are_right = false;
        self.known_use = RangeSet::default();
        self.store.seen_through.clear();
        self.store.right_roots.clear();
        self.store.forget_stand_ins();
        // A repair that stopped has not put right what only a key saw through.
        let ids = self.store.range(
            ROOT_TREE,
            Key::new(FIRST_SUBVOL, T_SUBVOL, 0),
            Key::MAX,
            usize::MAX,
        );
        for (k, _) in ids.unwrap_or_default() {
            if self.store.is_root_unlocked(k.objectid)
                && !matches!(self.contradicting_item(k.objectid), Ok(None))
            {
                self.store.lock_root(k.objectid);
            }
        }
        if let Err(e) = res
            && opts.salvage
            && e != NxfsError::NoMem
            && !self.store.needs_remount()
            && let Some((block, why)) = self.store.take_unread()
            && why == e
        {
            log.stopped = Some(if e == NxfsError::Io && self.store.copies_missing(block) {
                format!(
                    "a copy of block {block} is on a pool member that is missing or outdated, and may be good although the others are damaged: repair stopped. Bring the member back as it was; if it is lost, replace it first (nxfs replace), then salvage"
                )
            } else {
                format!(
                    "the device cannot read block {block}, and what it holds may be intact: repair stopped. Copy the image to a good drive first (for example with ddrescue) and salvage the copy"
                )
            });
            res = Ok(());
        }
        let damaged: Vec<u64> = off.parked.iter().map(|p| p.0).collect();
        for (root, keys) in off.parked {
            self.store.register_crypt_keys(root, keys);
        }
        // The check says itself if memory was short for it.
        res = res.and_then(|()| self.store.enough_memory());
        // What is selected can be another one now, or no longer read-only.
        if self.select_inner(selected).is_err() {
            res = res.and_then(|()| self.select_default());
        }
        if res.is_ok() {
            log.after = self.check();
        }
        // Left locked, or the next sync would reclaim in a damaged tree.
        for root in damaged {
            self.store.lock_root(root);
        }
        res?;
        Ok(log)
    }

    /// Before the deletion of an encrypted subvolume goes on: `known_use`.
    fn note_use(&mut self, off: &OffLimits) -> Result<()> {
        self.known_use = match off.deleting.is_empty() {
            true => RangeSet::default(),
            false => self.in_use(off)?,
        };
        Ok(())
    }

    /// Whether every node of an unlocked root's two trees can be read, and its
    /// item CRYPT_META.
    pub(super) fn encrypted_root_is_whole(&mut self, id: u64) -> Result<bool> {
        let res = self.store.walk(id, &mut |_, _| Ok(()));
        let res = res.and_then(|()| self.store.tag_tree_root(id));
        let res = res.and_then(|tags| match tags {
            Some(_) => self.store.walk(tag_tree_id(id), &mut |_, _| Ok(())),
            None => Ok(()),
        });
        Ok(unless_damaged(res)?.is_some())
    }

    /// Every tree repair may walk: all but the off-limits roots', and with
    /// the tag trees of the other encrypted roots.
    pub(super) fn repair_trees(&mut self, off: &OffLimits) -> Result<Vec<u64>> {
        let mut trees = Vec::new();
        for t in super::super::super::fsck::tree_ids(&mut self.store)? {
            if off.contains(new_tree_owner(t)) {
                continue;
            }
            if t >= FIRST_SUBVOL && !is_new_tree_id(t) && self.has_no_tree(t) == Ok(true) {
                continue;
            }
            trees.push(t);
            if self.store.is_root_unlocked(t) && self.store.tag_tree_root(t)?.is_some() {
                trees.push(tag_tree_id(t));
            }
        }
        Ok(trees)
    }

    /// Steps 2 and 3 but for the counts: which blocks are in use, the missing extent
    /// items, and the owners. `false`: free space cannot be told, nothing was
    /// written, and repair must stop.
    #[inline(never)]
    fn settle_space(&mut self, off: &mut OffLimits, log: &mut RepairLog) -> Result<bool> {
        let plan = self.plan_missing_extents(off)?;
        off.unread = plan.unread;

        // 1. Free space from the extent tree, after recreating the items
        // of blocks in use that have none.
        log.refused.extend(plan.refused);
        if plan.overlap {
            // Free space cannot be trusted or rebuilt, and every later step
            // allocates: stop before writing anything (a repair must not
            // place new nodes over blocks in use).
            log.refused.push(
                "free space not worked out again: extent items overlap (double allocation); repair stopped, nothing written".into(),
            );
            return Ok(false);
        } else {
            let say = |&(s, l, item): &(u64, u64, ExtentItem)| match item.backref {
                BackRef::Meta { owner, level } => format!(
                    "recreated metadata extent ({s}, {l}) of a live node (tree {owner}, level {level}, refcount {})",
                    item.refcount
                ),
                BackRef::Encrypted { subvol } => format!(
                    "recreated data extent ({s}, {l}) of encrypted subvolume {subvol} (refcount {})",
                    item.refcount
                ),
                BackRef::Data { ino, .. } => format!(
                    "recreated data extent ({s}, {l}) mapped by inode {ino} (refcount {})",
                    item.refcount
                ),
            };
            let (extra, mut protect, strays) = (plan.extra, plan.protect, plan.strays);
            for (s, l, _) in &extra {
                try_push(&mut protect, (*s, *l))?;
            }
            // First what needs no room, and after which nothing in use can be taken.
            let (before, after) = match self.txn_now(Class::Freeing, |v| {
                v.store.rebuild_free_space(&protect, plan.incomplete)
            }) {
                Ok(runs) => runs,
                Err(NxfsError::Corrupted) => {
                    // Damaged block-group items: the same rule as
                    // overlapping extents (the transaction aborted).
                    log.refused.push(
                            "free space not worked out again: damaged block-group items; repair stopped, nothing written".into(),
                        );
                    return Ok(false);
                }
                Err(e) => return Err(e),
            };
            if !(strays.is_empty() && plan.wrong.is_empty()) {
                let said = self.txn_now(Class::Freeing, |v| {
                    for k in &plan.wrong {
                        v.store.delete(EXTENT_TREE, k)?;
                    }
                    v.remove_strays(&strays)
                })?;
                log.actions.extend(said);
                log.actions.extend(plan.wrong.iter().map(|k| {
                    format!(
                        "removed the extent item ({}, {}), which cannot be one",
                        k.objectid, k.offset
                    )
                }));
            }
            // (Once: a second run finds it as the first one has left it.)
            if !off.space_is_right || before != after {
                log.actions.push(format!(
                    "bitmaps and numbers of used blocks worked out again from the extent tree ({before} free runs -> {after})"
                ));
            }
            off.space_is_right = true;
            let left = self.add_extent_items(&extra)?;
            let done = |i: &usize| left.binary_search(i).is_err();
            let made = extra.iter().enumerate().filter(|(i, _)| done(i));
            log.actions.extend(made.map(|(_, item)| say(item)));
            if !left.is_empty() {
                log.refused.push(format!(
                    "{} extents in use have no item, and there is no room for one: their blocks stay in use",
                    left.len()
                ));
                return Err(NxfsError::NoSpace);
            }
            for (start, len) in self.store.closed_groups()? {
                log.refused.push(format!(
                    "block group ({start}, {len}) stays closed: its bitmaps do not fit its number of used blocks, or are lost, and what is missing may belong to {}",
                    off.hidden_user()
                ));
            }
        }

        self.repair_owners(off, log)?;
        Ok(true)
    }

    /// Extent items for blocks in use that have none. Returns those without room.
    fn add_extent_items(&mut self, items: &[(u64, u64, ExtentItem)]) -> Result<Vec<usize>> {
        let cost = Cost {
            extents: 1,
            new_extents: 1,
            ..Cost::NONE
        };
        let mut left = self.in_steps(Class::Giving, &cost, items, |v, item| {
            v.store.add_extent_item(item)
        })?;
        // A node without one cannot be copied, so perhaps nothing at all could be
        // deleted. For these all is used but what deletions need.
        let mut nodes = Vec::new();
        for &i in &left {
            if items[i].2.is_node() {
                try_push(&mut nodes, i)?;
            }
        }
        let still = self.in_steps(Class::Freeing, &cost, &nodes, |v, &i| {
            v.store.add_extent_item(&items[i])?;
            match v.store.has_room_to_delete() {
                true => Ok(()),
                false => Err(NxfsError::NoSpace),
            }
        })?;
        let still: BTreeSet<usize> = still.into_iter().map(|at| nodes[at]).collect();
        left.retain(|i| still.contains(i) || nodes.binary_search(i).is_err());
        Ok(left)
    }

    /// All steps. If one finds no room, what nothing uses is given back at once, not
    /// only in step 7, and all of them follow once more (REPAIR 3, "On a full volume").
    fn repair_as_there_is_room(
        &mut self,
        opts: RepairOptions,
        off: &mut OffLimits,
        log: &mut RepairLog,
    ) -> Result<()> {
        let mut told = Told::default();
        let first = log.refused.len();
        let mut r = self.repair_steps(opts, off, &mut told, log);
        let full = |v: &Self, r| r == Err(NxfsError::NoSpace) && !v.store.needs_remount();
        if full(self, r) && self.free_leaks(opts, off, &mut told, log)? > 0 {
            log.refused.truncate(first);
            r = self.repair_steps(opts, off, &mut told, log);
        }
        if full(self, r) && !told.to_tell.is_empty() {
            self.tell_leaked(Vec::new(), &mut told, log)?;
        }
        if full(self, r) && !opts.salvage {
            // (Nothing was given up for it, and what was done stays.)
            log.stopped = Some(format!(
                "the volume is full, and a step found no room: repair stopped, {NO_ROOM}"
            ));
            r = Ok(());
        }
        // (Those that `find_lost_roots_again` has taken back.)
        log.refused.retain(|l| !l.is_empty());
        r
    }

    /// Why repair must stop before it writes anything (REPAIR 3, step 1): then nobody
    /// can say which blocks are in use. The trees of the volume can be read.
    #[inline(never)]
    fn cannot_go_on(&mut self) -> Result<Option<String>> {
        for tree in [EXTENT_TREE, DEVICE_TREE] {
            if tree == DEVICE_TREE && !self.store.is_pool() {
                continue;
            }
            let belongs = |ty: u8| match tree {
                EXTENT_TREE => ty == T_EXTENT,
                _ => matches!(ty, T_CHUNK | crate::format::registry::GONE | T_MIGRATE),
            };
            let mut wrong = None;
            self.store
                .range_visit(tree, Key::MIN, Key::MAX, usize::MAX, |k, _| {
                    wrong = (!belongs(k.ty)).then_some(*k);
                    Ok(wrong.is_none())
                })?;
            if let Some(k) = wrong {
                return Ok(Some(format!(
                    "tree {tree} has an item that does not belong there ({k:?}): it can have been one that names blocks in use"
                )));
            }
        }
        if !self.store.groups_are_right()? {
            return Ok(Some("damaged block-group items".into()));
        }
        Ok(self
            .item_places()?
            .overlap
            .then(|| "extent items overlap (double allocation)".into()))
    }

    fn repair_steps(
        &mut self,
        opts: RepairOptions,
        off: &mut OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<()> {
        for tree in self.repair_trees(off)? {
            if tree >= FIRST_SUBVOL {
                continue;
            }
            match self.store.walk(tree, &mut |_, _| Ok(())) {
                Ok(()) => {}
                Err(NxfsError::Corrupted) if opts.salvage => {
                    log.refused.push(format!(
                        "refused: damaged non-subvolume tree {tree}; --salvage only rebuilds subvolume trees; no change"
                    ));
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(why) = self.cannot_go_on()? {
            log.refused.push(format!(
                "free space not worked out again: {why}; repair stopped, nothing written"
            ));
            return Ok(());
        }
        off.odd = self.find_odd_items(off)?;
        // Nothing is lost by that, and nothing is guessed.
        if !off.odd.damaged.is_empty() && self.rebuild_inner_nodes(off, false, log)? {
            off.odd = self.find_odd_items(off)?;
        }
        // Without `--salvage` a damaged subvolume stops it. (A damaged node in the new
        // tree of a salvage stops nothing.)
        for tree in self.repair_trees(off)? {
            if tree >= FIRST_SUBVOL && !opts.salvage && !is_new_tree_id(tree) {
                self.store.walk(tree, &mut |_, _| Ok(()))?;
            }
        }
        // Salvage allocates before step 1 can run (step 1 needs whole trees),
        // so bitmaps that show blocks in use as free are corrected first.
        if opts.salvage && !self.unlist_used_blocks(off, log)? {
            return Ok(());
        }
        if opts.salvage
            && !off.odd.damaged.is_empty()
            && self.rebuild_inner_nodes(off, true, log)?
        {
            off.odd = self.find_odd_items(off)?;
        }
        if opts.salvage && !off.odd.damaged.is_empty() && self.keep_hidden_roots(off, log)? {
            off.odd = self.find_odd_items(off)?;
        }
        let first = log.refused.len();
        if !self.settle_space(off, log)? {
            return Ok(());
        }
        let waiting = first..log.refused.len();
        // Reference counts that are too low go first: dropping a reference would
        // free what others still use, and so would copying a node.
        let raise = opts.raise_refcounts || opts.salvage;
        let low = self.raise_low_refcounts(raise, off, log)?;
        if low > 0 && !raise {
            log.refused.push(format!(
                "{low} extents have more references than their count says: repair ends here, as every further step could free data in use, and so could a read-write mount. With --raise-refcounts it goes on"
            ));
            return Ok(());
        }
        self.correct_subvols(log)?;
        self.correct_generations(off, log)?;
        self.close_subvols(log)?;
        self.correct_fills(off, log)?;
        // 4. Before anything new is made.
        self.raise_numbers(off, log)?;
        if let Some(id) = opts.drop_tree {
            log.dropped = Some(self.drop_tree(id, off)?);
            return Ok(());
        }
        // (Step 5 drops the marks of those that are missing.)
        let deleted = self.deleted_inodes()?;
        told.deleted.extend(deleted);
        self.settle_new_trees(off, opts.salvage, log)?;
        if opts.salvage && self.salvage_subvolumes(off, told, log)? {
            // The view can be complete now: then what had to wait is done.
            let waited = !off.view_complete();
            self.find_lost_roots_again(off, log)?;
            off.odd = self.find_odd_items(off)?;
            off.unread = false;
            if waited {
                if off.view_complete() {
                    log.refused.drain(waiting);
                }
                if !self.settle_space(off, log)? {
                    return Ok(());
                }
            }
        }
        let odd = core::mem::take(&mut off.odd);
        self.tell_odd_items(&odd, log)?;
        off.odd = odd;

        // 5. Pending reclamation (including incomplete receives).
        // (Only marked here. The reclamation knows how to go on past damage, and
        // must not start before the marks have been judged.)
        for id in self.txn_now(Class::Freeing, |v| v.receiving_to_deleting())? {
            log.actions
                .push(format!("removed incomplete receive subvolume {id}"));
        }
        if self.settle_marks(off, log)? {
            // What the owners say is right now, and no other user can be
            // hidden: a deletion that something wrong stopped goes on.
            self.owners_are_right = off.view_complete();
            self.stuck.retain(|k| k.ty != T_SUBVOL);
            self.dropping.clear();
            self.note_use(off)?;
            // An inode with a wrong counter stops it. Step 3 corrects
            // those, and the reclamation at the end goes on from here.
            match self.reclaim(u64::MAX) {
                Ok(0) => {}
                Ok(n) => log.actions.push(format!("reclaimed {n} pending objects")),
                Err(e) => return Err(e),
            }
        }
        let left: BTreeSet<u64> = self.subvol_entries()?.iter().map(|e| e.0).collect();
        off.deleting.retain(|id| left.contains(id));

        // 6. Names, per live subvolume. An encrypted one needs the key for that.
        let mut left_out = BTreeSet::new();
        for (id, flags) in self.subvol_entries()? {
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 || off.contains(id) {
                continue;
            }
            if self.repair_files_of(id, opts, off, told, log)? > 0 {
                left_out.insert(id);
            }
        }

        if off.view_complete() {
            self.remove_bad_new_trees(log)?;
        }
        // 7. Extents.
        let extent_opts = RepairOptions {
            raise_refcounts: raise,
            ..opts
        };
        self.repair_extents(extent_opts, off, told, log)?;

        // What had no room can have it now.
        for (id, _) in self.subvol_entries()? {
            if !left_out.contains(&id) {
                continue;
            }
            let n = self.repair_files_of(id, opts, off, told, log)?;
            if n > 0 {
                log.refused.push(format!(
                    "subvolume {id}: {n} steps were left out, as the volume is full: what they were for is as it was. Make room and repair again"
                ));
            }
        }
        if !left_out.is_empty() {
            self.repair_extents(extent_opts, off, told, log)?;
        }

        // 5. Checksums (candidate blocks gathered outside the transaction,
        // since gathering switches subvolumes).
        let runs = self.mapped_regular_blocks(off)?;
        self.tidy_checksums(off, &runs, log)?;
        let frozen = self.frozen_subvols()?;
        self.repair_checksums(opts, &runs, &frozen, log)?;

        // Reclaim anything step 3 orphaned. A mark can have become a stray
        // one: salvage finds names again.
        if self.settle_marks(off, log)? {
            // What step 2 passed over may be right by now.
            self.stuck.clear();
            self.dropping.clear();
            self.note_use(off)?;
            match self.reclaim(u64::MAX)? {
                0 => {}
                n => log
                    .actions
                    .push(format!("reclaimed {n} objects orphaned by repair")),
            }
            if let Some(k) = self.stuck.first() {
                log.refused.push(format!(
                    "{} deleted files or subvolumes are damaged (the first: {} subvolume {}): not reclaimed, they keep their space",
                    self.stuck.len(),
                    match k.ty {
                        T_SUBVOL => "all of".into(),
                        _ if k.offset == 0 => "the marks in".into(),
                        _ => format!("inode {} of", k.offset),
                    },
                    k.objectid
                ));
            }
        }
        self.repair_basic(off, log)?;
        self.repair_default(log)
    }

    /// The files of subvolume `id`, and lines on them. Returns how many steps had no room.
    fn repair_files_of(
        &mut self,
        id: u64,
        opts: RepairOptions,
        off: &OffLimits,
        told: &mut Told,
        log: &mut RepairLog,
    ) -> Result<u64> {
        // (Its own lines follow those that were told.)
        self.tell_now(log);
        let all = (id, 0)..=(id, u64::MAX);
        let before = told.gone.range(all.clone());
        let more = told.to_tell.range(all.clone());
        let before = before.chain(more.map(|(k, g)| (k, &g.told_names)));
        let mut ns = FilesLog {
            deleted: told.deleted.range(all).map(|d| d.1).collect(),
            told_before: before.map(|(k, names)| (k.1, names.clone())).collect(),
            ..FilesLog::default()
        };
        let how = match opts.salvage {
            true => How::Salvage,
            false => How::Careful,
        };
        let selected = self.store.selected();
        self.store.select_subvol(id)?;
        let encrypted = self.selected_is_encrypted();
        let r = self.repair_files(id, how, &off.odd.kinds, &mut ns);
        let back = self.store.select_subvol(selected);
        let left_out = ns.left_out;
        self.tell_files(
            id,
            encrypted,
            ns,
            &told.deleted,
            &[],
            &mut told.to_tell,
            log,
        )?;
        r.and(back)?;
        Ok(left_out)
    }

    /// What `repair_files` did in subvolume `id`, or a salvage found gone, for the user.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn tell_files(
        &mut self,
        id: u64,
        encrypted: bool,
        ns: FilesLog,
        deleted: &BTreeSet<(u64, u64)>,
        ranges: &[LostRange],
        gone: &mut BTreeMap<(u64, u64), GoneInode>,
        log: &mut RepairLog,
    ) -> Result<()> {
        log.actions.extend(ns.acts);
        log.refused.extend(ns.refused);
        log.lost.extend(ns.lost);
        log.lost_told += ns.told;
        if ns.renewed {
            self.say_renewed(id, log);
        }
        for (ino, g) in ns.gone {
            // (Nobody misses what was deleted.)
            if deleted.contains(&(id, ino)) || g.stays {
                continue;
            }
            log.lost.extend(self.names_gone(id, ino, &g, encrypted));
            gone.insert((id, ino), g);
        }
        for (ino, n) in ns.lost_blocks {
            // (The lines on its ranges say more.)
            if !ranges.iter().any(|r| r.ino == ino) {
                log.lost.push(self.blocks_gone(id, ino, n));
            }
        }
        for (ino, n) in ns.lost_xattrs {
            log.lost.push(self.xattrs_gone(id, ino, n));
        }
        Ok(())
    }

    /// Lines on the names of `ino`, which is gone.
    pub(super) fn names_gone(
        &mut self,
        id: u64,
        ino: u64,
        g: &GoneInode,
        encrypted: bool,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for (dir, name) in &g.names {
            let dir = self.name_of(id, *dir);
            let name = match encrypted {
                true => "a name".into(),
                false => format!("{:?}", String::from_utf8_lossy(name)),
            };
            out.push(format!(
                "{name} in directory {dir}: gone: inode {ino} {}",
                match g.symlink {
                    true => "is a symbolic link that lost its target",
                    false => "could not be read",
                }
            ));
        }
        out
    }

    pub(super) fn blocks_gone(&mut self, id: u64, ino: u64, n: u64) -> String {
        let what = self.name_of(id, ino);
        format!(
            "{what}: {n} blocks that the inode counted are not mapped: what they held is lost and READS AS ZEROS"
        )
    }

    pub(super) fn xattrs_gone(&mut self, id: u64, ino: u64, n: u64) -> String {
        format!(
            "{}: {n} extended attributes are lost",
            self.name_of(id, ino)
        )
    }

    /// A line on a lost range, unless its file was deleted.
    pub(super) fn tell_range(&mut self, r: &LostRange, log: &mut RepairLog) -> Result<()> {
        let item = self.store.get(r.subvol, &Key::new(r.ino, T_INODE, 0))?;
        if item.is_some_and(|i| InodeItem::decode(&i).is_ok_and(|i| i.nlink > 0)) {
            let line = self.describe_lost(r);
            log.lost.push(line);
        }
        Ok(())
    }

    /// Items SALVAGE that cannot be decoded: what they led to is a leak.
    fn remove_bad_new_trees(&mut self, log: &mut RepairLog) -> Result<()> {
        for id in self.store.new_trees()? {
            if unless_damaged(self.store.new_tree(id))?.is_none() {
                self.txn_now(Class::Freeing, |v| v.store.forget_new_tree(id))?;
                log.actions.push(format!(
                    "removed the item of an unfinished salvage of subvolume {id}, which could not be read"
                ));
            }
        }
        Ok(())
    }

    /// The default subvolume has to be a plain one that lives (REPAIR 3, step 9).
    fn repair_default(&mut self, log: &mut RepairLog) -> Result<()> {
        let old = match self.default_subvol() {
            Err(NxfsError::Corrupted) => 0,
            r => r?,
        };
        let not = SUBVOL_DELETING | SUBVOL_RECEIVING | SUBVOL_F_ENCRYPTED;
        let mut live = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            if flags & not == 0 {
                try_push(&mut live, id)?;
            }
        }
        if live.contains(&old) {
            return Ok(());
        }
        // (They come in order, and 256 is the first one there can be.)
        let Some(&new) = live.first() else {
            log.refused
                .push("there is no plain subvolume left that could be the default one".into());
            return Ok(());
        };
        self.txn_now(Class::Giving, |v| {
            v.store.insert_over(
                ROOT_TREE,
                super::super::subvol::default_key(),
                &new.to_le_bytes(),
                8,
            )
        })?;
        log.actions.push(format!(
            "the default subvolume was {old}, which cannot be mounted: it is {new} now"
        ));
        Ok(())
    }
}
