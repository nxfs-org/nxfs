// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! REPAIR 3, step 6: the files of one subvolume. Nothing here takes away what
//! only a loss of data can explain, unless `--salvage` was given.

use super::salvage::{Losses, Source, set_kind};
use super::*;
use crate::format::items::check_item;
use crate::format::node::Tree;
use crate::format::registry::item_class;

/// A name: folder, index, inode, name.
pub(super) type Name = (u64, u64, u64, Vec<u8>);

/// How the files of a subvolume are repaired.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum How {
    /// What belongs to a missing inode stays.
    Careful,
    /// It goes (`--salvage`).
    Salvage,
    /// The tree is a new one, without the items that were lost: names are
    /// made anew from what is left of them.
    NewTree,
}

/// Items of an inode that is missing.
#[derive(Default)]
pub(super) struct Rest {
    pub(super) keys: Vec<Key>,
    pub(super) blocks: u64,
    /// One of them is not right in itself: it can be the inode.
    pub(super) odd: bool,
}

/// What the tree of a subvolume says about its files.
#[derive(Default)]
pub(super) struct Files {
    pub(super) inodes: BTreeMap<u64, InodeItem>,
    /// Inodes of which the item is there, but cannot be read.
    pub(super) unread: BTreeSet<u64>,
    pub(super) missing: BTreeMap<u64, Rest>,
    /// Inodes with another item that is not right in itself.
    pub(super) odd: BTreeSet<u64>,
    /// Folder and index of those that stand where an entry belongs.
    pub(super) odd_index: BTreeSet<(u64, u64)>,
    /// How many such items, and the first.
    others: u64,
    first: Option<Key>,
    /// One of them can have been a name.
    pub(super) names_hidden: bool,
    /// Folder and index: inode, type, name.
    pub(super) index: BTreeMap<(u64, u64), (u64, u8, Vec<u8>)>,
    /// Folder and hash.
    pub(super) hashes: Vec<(u64, u64, HashEntry)>,
    pub(super) refs: BTreeMap<Name, Key>,
    /// References that are there twice.
    pub(super) spare_refs: Vec<(Key, Name)>,
    /// Inode, hash, name.
    pub(super) xattrs: Vec<(u64, u64, Vec<u8>)>,
    /// Items with hashes of which the list goes on in the next one.
    pub(super) goes_on: BTreeSet<Key>,
    /// Such items without an entry, which nothing goes through.
    pub(super) empty: Vec<Key>,
    /// Inodes with file extents, and how many blocks they have.
    pub(super) blocks: BTreeMap<u64, u64>,
    /// Where the last extent ends that is not only preallocated.
    pub(super) written: BTreeMap<u64, u64>,
    /// Inodes whose content is in the tree, and how long it is. `None`: there is
    /// something else too.
    content: BTreeMap<u64, Option<u64>>,
}

impl Files {
    /// The inode is there, whether its item can be read or not, or something else
    /// of it is that stays.
    pub(super) fn is_there(&self, ino: u64) -> bool {
        self.inodes.contains_key(&ino)
            || self.unread.contains(&ino)
            || self.missing.contains_key(&ino)
    }

    pub(super) fn is_dir(&self, ino: u64) -> bool {
        self.inodes.get(&ino).is_some_and(InodeItem::is_dir)
    }

    /// The root folder has lost its inode and gets a new one when there is room.
    pub(super) fn waits_for_root(&self) -> bool {
        !self.inodes.contains_key(&ROOT_INO) && !self.unread.contains(&ROOT_INO)
    }

    /// Whether folder `dir` can have had a name that only the reference back still
    /// knows: something of it cannot be read, or it gets its inode later.
    pub(super) fn may_have_name(&self, dir: u64) -> bool {
        self.names_hidden
            || !self.inodes.contains_key(&dir) && (dir == ROOT_INO || self.is_there(dir))
    }

    /// Whether a search finds what stands at `at` and has the hash `h`: all items
    /// before it have to go on.
    pub(super) fn on_chain(&self, at: Key, h: u64) -> bool {
        h <= at.offset
            && at.offset - h < MAX_HASH_CHAIN
            && (h..at.offset).all(|x| self.goes_on.contains(&Key { offset: x, ..at }))
    }

    /// The folders with entries.
    fn filled(&self) -> BTreeSet<u64> {
        let index = self.index.keys().map(|k| k.0);
        index.chain(self.hashes.iter().map(|h| h.0)).collect()
    }
}

/// What `repair_files` did, and what it could not do.
#[derive(Default)]
pub(super) struct FilesLog {
    pub(super) acts: Vec<String>,
    pub(super) refused: Vec<String>,
    pub(super) lost: Vec<String>,
    /// Inodes that counted more blocks, or attributes, than are left.
    pub(super) lost_blocks: Vec<(u64, u64)>,
    pub(super) lost_xattrs: Vec<(u64, u64)>,
    /// Inodes that are missing although something names them, or belongs to
    /// them.
    pub(super) gone: BTreeMap<u64, GoneInode>,
    /// Lines on losses are made and told before the commit that makes them final: after
    /// a power cut nothing else would tell of them. (Those of a new tree are final when
    /// it takes the place of the old one.)
    pub(super) at_once: bool,
    /// So many of `lost` the user can have read already (`set_tell_lost`).
    pub(super) told: usize,
    /// Inodes that were deleted: nobody misses them.
    pub(super) deleted: BTreeSet<u64>,
    /// Inodes that an earlier pass told of, with the names in its lines.
    pub(super) told_before: BTreeMap<u64, GoneNames>,
    /// What there was at the last commit: `acts`, `lost`, `renewed`.
    pub(super) kept: (usize, usize, bool),
    /// The subvolume got a new identity.
    pub(super) renewed: bool,
    pub(super) asked: bool,
    /// Steps that there was no room for.
    pub(super) left_out: u64,
}

/// A name in a message: those of an encrypted subvolume stay out of it.
pub(super) fn shown(name: &[u8], index: u64, encrypted: bool) -> String {
    match encrypted {
        true => format!("at index {index}"),
        false => format!("{:?}", String::from_utf8_lossy(name)),
    }
}

/// So many changed nodes make a commit.
const STEPS_PER_COMMIT: usize = 256;

/// Room that a dynamic pool makes for steps of a repair when it runs out.
pub(super) const CHUNK_FOR_STEPS: u64 = 2 * STEPS_PER_COMMIT as u64;

impl<D: BlockDevice> Volume<D> {
    /// One change to the selected subvolume `id`. It is done as a whole or not at
    /// all; several can be in one commit. `None`: there is no room for it, and
    /// nothing that follows from it may be done either. What is lost by it is in
    /// `log` before the next step: only that one, or the end, commits.
    pub(super) fn step<T>(
        &mut self,
        id: u64,
        log: &mut FilesLog,
        f: &mut dyn FnMut(&mut Self) -> Result<T>,
    ) -> Result<Option<T>> {
        let many = self.store.dirty_len() >= STEPS_PER_COMMIT || self.store.batch_is_long();
        #[cfg(test)]
        let many = many || super::TEST_COMMIT_EACH_STEP.with(core::cell::Cell::get);
        if self.store.in_txn() && many {
            self.commit_files(id, log)?;
        }
        let mut may_grow = self.store.is_dynamic();
        loop {
            let alone = !self.store.in_txn();
            if alone {
                if self.changes_lost() {
                    return Err(NxfsError::Io);
                }
                self.store.begin()?;
                self.store.enter(Class::Giving, &Cost::NONE);
            }
            let sp = self.store.savepoint().ok_or(NxfsError::Invalid)?;
            let ask = !log.asked;
            let r = self.changing(id, ask, f);
            let r = r.and_then(|x| self.store.not_poisoned().map(|()| x));
            // (The commit has to fit as well.)
            let r = r.and_then(|x| match self.store.has_room(Class::Giving, &Cost::NONE) {
                true => Ok(x),
                false => Err(NxfsError::NoSpace),
            });
            match r {
                Ok((new, x)) => {
                    self.store.release_savepoint();
                    log.asked |= new.is_some();
                    log.renewed |= new == Some(true);
                    if new.is_none() && alone {
                        self.store.abort();
                    }
                    return Ok(Some(x));
                }
                Err(e) => {
                    self.store.rollback(sp);
                    match e {
                        // What was freed before it can be used after a commit.
                        NxfsError::NoSpace if !alone => self.commit_files(id, log)?,
                        NxfsError::NoSpace => {
                            self.store.abort();
                            if core::mem::take(&mut may_grow) {
                                match self.grow_for_repair(CHUNK_FOR_STEPS, 0) {
                                    Ok(_) => continue,
                                    Err(NxfsError::NoSpace) => {}
                                    Err(e) => return Err(e),
                                }
                            }
                            log.left_out += 1;
                            return Ok(None);
                        }
                        e => {
                            self.store.abort();
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    /// `f`, and if that is the first change (`first`) of subvolume `id`, a new identity
    /// for one that must not change. Whether it got one; `None`: `f` has changed nothing.
    fn changing<T>(
        &mut self,
        id: u64,
        first: bool,
        f: &mut dyn FnMut(&mut Self) -> Result<T>,
    ) -> Result<(Option<bool>, T)> {
        if !first {
            return Ok((Some(false), f(self)?));
        }
        let key = Key::new(id, T_SUBVOL, 0);
        let before = self.store.get(ROOT_TREE, &key)?;
        let x = f(self)?;
        // (Whatever changes in a tree gives it a new root node.)
        let changed = self.store.root_of(id)?.generation == self.store.txn_gen()
            || self.store.get(ROOT_TREE, &key)? != before;
        let new = match changed {
            true => Some(self.renew_identity(id)?),
            false => None,
        };
        Ok((new, x))
    }

    /// Commit the steps so far. What they lost is told first.
    fn commit_files(&mut self, id: u64, log: &mut FilesLog) -> Result<()> {
        if log.at_once {
            self.say_losses(id, log);
            if let Some(tell) = self.tell_lost {
                log.lost[log.told..].iter().for_each(|line| tell(line));
                log.told = log.lost.len();
            }
        }
        // (Those are told now, whether the commit succeeds or not.)
        log.kept.1 = log.lost.len();
        self.commit_batch()?;
        log.kept = (log.acts.len(), log.lost.len(), log.renewed);
        Ok(())
    }

    /// Lines on what `log` has without one.
    fn say_losses(&mut self, id: u64, log: &mut FilesLog) {
        let encrypted = self.selected_is_encrypted();
        for (&ino, g) in &mut log.gone {
            // (Nobody misses what was deleted.)
            if g.stays || log.deleted.contains(&ino) {
                continue;
            }
            if let Some(names) = log.told_before.remove(&ino) {
                g.told_names.extend(names);
                g.said = true;
            }
            g.names.retain(|n| !g.told_names.contains(n));
            if g.names.is_empty() && !g.said {
                log.lost.push(g.line_without_name(id, ino, g.had));
            }
            // (Another name of it can come later.)
            log.lost.extend(self.names_gone(id, ino, g, encrypted));
            g.told_names.append(&mut g.names);
            g.said = true;
        }
        for (ino, n) in core::mem::take(&mut log.lost_blocks) {
            log.lost.push(self.blocks_gone(id, ino, n));
        }
        for (ino, n) in core::mem::take(&mut log.lost_xattrs) {
            log.lost.push(self.xattrs_gone(id, ino, n));
        }
    }

    /// Repair the files of the selected subvolume `id`. After an error `log` has what was
    /// committed until then.
    #[inline(never)]
    pub(super) fn repair_files(
        &mut self,
        id: u64,
        how: How,
        kinds: &BTreeMap<(u64, u64), u8>,
        log: &mut FilesLog,
    ) -> Result<()> {
        // (Its identity changes when the new tree takes its place.)
        log.asked = how == How::NewTree;
        log.at_once = how != How::NewTree;
        let r = self.repair_files_in(id, how, kinds, log);
        let r = r.and_then(|()| self.commit_files(id, log));
        if r.is_err() {
            if self.store.in_txn() {
                self.store.abort();
            }
            log.acts.truncate(log.kept.0);
            log.lost.truncate(log.kept.1);
            log.renewed = log.kept.2;
            log.gone.retain(|_, g| g.said);
            log.lost_blocks.clear();
            log.lost_xattrs.clear();
        }
        r
    }

    #[inline(never)]
    fn repair_files_in(
        &mut self,
        id: u64,
        how: How,
        kinds: &BTreeMap<(u64, u64), u8>,
        log: &mut FilesLog,
    ) -> Result<()> {
        self.correct_kinds(id, kinds, log)?;
        let mut f = self.read_files()?;
        self.tell_odd_files(id, &f, log);
        self.make_root(id, how, &mut f, log)?;
        self.settle_missing(id, how, &mut f, log)?;
        let without = self.remove_empty_links(id, how, &mut f, log)?;
        if how == How::NewTree {
            self.commit_batch()?;
            let (acts, lost) = self.txn_with_chunks(&mut |v| v.rebuild_names(id, &without))?;
            log.acts.extend(acts);
            log.lost.extend(lost);
            f = self.read_files()?;
        }
        self.rechain_xattrs(id, &f, log)?;
        let links = self.settle_names(id, how, &mut f, log)?;
        self.settle_adrift(id, &f, links, log)?;
        self.remove_empty_items(id, &f, log)?;
        self.settle_counts(id, log)
    }

    /// All items of the selected subvolume that belong to files.
    #[inline(never)]
    pub(super) fn read_files(&mut self) -> Result<Files> {
        let items = self.store.range(SV, Key::MIN, Key::MAX, usize::MAX)?;
        self.files_of(&items)
    }

    /// What `items` of the selected subvolume say.
    fn files_of(&self, items: &[(Key, Vec<u8>)]) -> Result<Files> {
        let mut f = Files::default();
        let vol = self.store.item_volume();
        let sv = self.store.selected();
        let tree = match self.selected_is_encrypted() {
            true => Tree::Encrypted(sv),
            false => Tree::Plain(sv),
        };
        for (k, _) in items.iter().filter(|(k, _)| k.ty == T_INODE) {
            f.unread.insert(k.objectid);
        }
        for (k, v) in items {
            let ino = k.objectid;
            // (Those of no file, and what a later version has added.)
            if ino == 0 {
                continue;
            }
            if !f.unread.contains(&ino) && !f.inodes.contains_key(&ino) {
                let rest = f.missing.entry(ino).or_default();
                try_push(&mut rest.keys, *k)?;
            }
            if check_item(&vol, tree, *k, v).is_err() {
                self.note_odd(&mut f, k);
                continue;
            }
            if item_class(k.ty) == Some(crate::format::registry::Class::Compat) {
                continue;
            }
            self.note_item(&mut f, k, v)?;
        }
        Ok(f)
    }

    fn note_odd(&self, f: &mut Files, k: &Key) {
        if let Some(rest) = f.missing.get_mut(&k.objectid) {
            rest.odd = true;
        }
        if k.ty == T_INODE && k.offset == 0 {
            return; // it stays in `unread`
        }
        f.others += 1;
        f.first.get_or_insert(*k);
        f.odd.insert(k.objectid);
        if k.ty == T_DIR_INDEX {
            f.odd_index.insert((k.objectid, k.offset));
        }
        f.names_hidden |= !matches!(k.ty, T_EXTENT_DATA | T_XATTR);
    }

    fn note_item(&self, f: &mut Files, k: &Key, v: &[u8]) -> Result<()> {
        let ino = k.objectid;
        match k.ty {
            T_INODE => {
                f.inodes.insert(ino, InodeItem::decode(v)?);
                f.unread.remove(&ino);
            }
            T_DIR_INDEX => {
                f.index.insert((ino, k.offset), decode_index(v)?);
            }
            T_DIR_HASH => {
                let (cont, list) = decode_hash(v)?;
                if cont.goes_on() {
                    f.goes_on.insert(*k);
                } else if list.is_empty() {
                    f.empty.push(*k);
                }
                for e in list {
                    try_push(&mut f.hashes, (ino, k.offset, e))?;
                }
            }
            T_INODE_REF => {
                for (index, name) in decode_refs(v)? {
                    note_ref(f, *k, (k.offset, index, ino, name));
                }
            }
            T_INODE_EXTREF => {
                for (dir, index, name) in decode_extrefs(v)? {
                    let here = self.extref_hash(dir, &name)? == k.offset;
                    let name = (dir, index, ino, name);
                    match here {
                        true => note_ref(f, *k, name),
                        // Nothing finds it there.
                        false => f.spare_refs.push((*k, name)),
                    }
                }
            }
            T_EXTENT_DATA => {
                let e = FileExtent::decode(v)?;
                *f.blocks.entry(ino).or_default() += e.blocks();
                let len = (e.kind == EXT_INLINE && k.offset == 0).then_some(e.num_bytes);
                let all = f.content.entry(ino);
                all.and_modify(|n| *n = None).or_insert(len);
                if e.kind != EXT_PREALLOC {
                    f.written.insert(ino, extent_end(k, &e));
                }
                if let Some(rest) = f.missing.get_mut(&ino) {
                    rest.blocks += e.blocks();
                }
            }
            T_XATTR => {
                let (cont, list) = decode_xattrs(v)?;
                if cont.goes_on() {
                    f.goes_on.insert(*k);
                } else if list.is_empty() {
                    f.empty.push(*k);
                }
                for e in list {
                    try_push(&mut f.xattrs, (ino, k.offset, e.name))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn tell_odd_files(&self, id: u64, f: &Files, log: &mut FilesLog) {
        for ino in &f.unread {
            log.refused.push(format!(
                "subvolume {id}: the item of inode {ino} cannot be read: the inode is left alone, with its data and names"
            ));
        }
        if let Some(k) = f.first {
            log.refused.push(format!(
                "subvolume {id}: {} other items cannot be read or used (the first: {k:?}): left alone, with what depends on them",
                f.others
            ));
        }
    }

    /// Give each inode in `kinds` the type that its names say (`find_odd_in`).
    fn correct_kinds(
        &mut self,
        id: u64,
        kinds: &BTreeMap<(u64, u64), u8>,
        log: &mut FilesLog,
    ) -> Result<()> {
        for (&(_, ino), &kind) in kinds.range((id, 0)..=(id, u64::MAX)) {
            let done = self.step(id, log, &mut |v| {
                let k = Key::new(ino, T_INODE, 0);
                let mut item = v.store.get(SV, &k)?.ok_or(NxfsError::Corrupted)?;
                let old = inode_item::InodeRef::over(&item)?.mode();
                set_kind(&mut item, kind)?;
                v.store.insert(SV, k, &item)?;
                Ok(old >> 12 & 0xf)
            })?;
            if let Some(old) = done {
                log.acts.push(format!(
                    "subvolume {id}: inode {ino} had type {old}, but its names and items say {kind}: corrected"
                ));
            }
        }
        Ok(())
    }

    /// A subvolume without the inode of its root folder gets a new one, and what is
    /// in the folder is in it as before.
    fn make_root(&mut self, id: u64, how: How, f: &mut Files, log: &mut FilesLog) -> Result<()> {
        if !f.waits_for_root() {
            return Ok(());
        }
        let index = f.index.range((ROOT_INO, 0)..=(ROOT_INO, u64::MAX));
        let index = index.map(|(k, _)| k.1);
        let of_hash = f.hashes.iter().filter(|h| h.0 == ROOT_INO);
        let of_refs = f.refs.keys().filter(|n| n.0 == ROOT_INO).map(|n| n.1);
        let last = index.chain(of_hash.map(|h| h.2.index)).chain(of_refs).max();
        let next_index = last.map_or(FIRST_INDEX, |i| i.saturating_add(1).max(FIRST_INDEX));
        let made = self.step(id, log, &mut |v| {
            // (Nothing tells who could look into it.)
            let mut item = InodeItem::new_dir(v.store.txn_gen(), 0o700, v.now);
            item.next_index = next_index;
            v.put_inode(ROOT_INO, &mut item)?;
            Ok(item)
        })?;
        if let Some(item) = made {
            f.missing.remove(&ROOT_INO);
            f.inodes.insert(ROOT_INO, item);
            log.acts
                .push(format!("subvolume {id}: made a new root directory"));
            if how == How::NewTree {
                return Ok(()); // (`build_new_tree` says it.)
            }
            log.lost.push(format!(
                "subvolume {id}: the inode of the root directory could not be read: its owner and permissions are lost, and maybe extended attributes and ACLs; it was made anew for root only (mode 0700)"
            ));
        }
        Ok(())
    }

    /// Inodes that are missing, but have items. No power cut leaves that: the inode
    /// goes last. So something was lost, and the user has to say that it may go.
    #[inline(never)]
    fn settle_missing(
        &mut self,
        id: u64,
        how: How,
        f: &mut Files,
        log: &mut FilesLog,
    ) -> Result<()> {
        let encrypted = self.selected_is_encrypted();
        let mut names: BTreeMap<u64, BTreeSet<(u64, Vec<u8>)>> = BTreeMap::new();
        for (dir, child, name) in all_names(f) {
            if f.missing.contains_key(&child) {
                names.entry(child).or_default().insert((dir, name.to_vec()));
            }
        }
        let safe = how != How::Careful && self.keep_named_files(id, f, log)?;
        let mut gone: BTreeSet<u64> = BTreeSet::new();
        let mut removed = 0u64;
        for (ino, rest) in core::mem::take(&mut f.missing) {
            let mut g = GoneInode {
                stays: true,
                file: rest.keys.iter().any(|k| k.ty == T_EXTENT_DATA),
                directory: rest
                    .keys
                    .iter()
                    .any(|k| matches!(k.ty, T_DIR_INDEX | T_DIR_HASH)),
                names: names.remove(&ino).unwrap_or_default(),
                had: rest.blocks,
                ..GoneInode::default()
            };
            let mut left = rest.keys.as_slice();
            // (A root folder that found no room for its new inode gets it later.)
            if safe && !rest.odd && ino != ROOT_INO {
                while !left.is_empty() {
                    let (now, later) = left.split_at(left.len().min(64));
                    // (Each of these steps can commit the one before.)
                    if left.len() < rest.keys.len() && !log.gone.contains_key(&ino) {
                        g.stays = false;
                        log.gone.insert(ino, core::mem::take(&mut g));
                    }
                    let done = self.step(id, log, &mut |v| {
                        now.iter().try_for_each(|k| v.delete_file_item(k))
                    })?;
                    if done.is_none() {
                        break;
                    }
                    removed += now.len() as u64;
                    left = later;
                }
            }
            // (Half of it is no file any more, either.)
            g = log.gone.remove(&ino).unwrap_or(g);
            if left.is_empty() {
                g.stays = false;
                gone.insert(ino);
            } else {
                let names: Vec<String> = g
                    .names
                    .iter()
                    .take(8)
                    .map(|(dir, n)| match encrypted {
                        true => format!("one in directory {dir}"),
                        false => format!("{:?} in directory {dir}", String::from_utf8_lossy(n)),
                    })
                    .collect();
                log.refused.push(format!(
                    "subvolume {id}: inode {ino} is missing, but {} items of it are there, with {} blocks of data{}{}: {} left as it is{}",
                    left.len(),
                    rest.blocks,
                    if names.is_empty() { "" } else { ". Its names: " },
                    names.join(", "),
                    match left.len() == rest.keys.len() {
                        true => "all of it is",
                        false => "there was no room to remove them, so the rest is",
                    },
                    match (how, rest.odd) {
                        (_, true) => ", as one of them cannot be read, and can be the inode",
                        (How::Careful, _) => "; --salvage removes it",
                        _ => "",
                    }
                ));
                f.missing.insert(
                    ino,
                    Rest {
                        keys: left.to_vec(),
                        ..rest
                    },
                );
            }
            log.gone.insert(ino, g);
        }
        if !gone.is_empty() {
            f.index.retain(|k, _| !gone.contains(&k.0));
            f.hashes.retain(|h| !gone.contains(&h.0));
            f.refs.retain(|n, _| !gone.contains(&n.2));
            f.spare_refs.retain(|r| !gone.contains(&r.1.2));
        }
        if removed > 0 {
            log.acts.push(format!(
                "subvolume {id}: removed {removed} items of missing inodes"
            ));
        }
        Ok(())
    }

    /// A folder that is missing has a name of an inode without links: so that one is
    /// not deleted (REPAIR 3, step 5), and has to look like it before the name goes.
    /// `false`: there is no room for that.
    fn keep_named_files(&mut self, id: u64, f: &mut Files, log: &mut FilesLog) -> Result<bool> {
        let index = f.index.iter().map(|(k, e)| (k.0, e.0));
        let hashes = f.hashes.iter().map(|h| (h.0, h.2.ino));
        let named = index.chain(hashes);
        let named: BTreeSet<u64> = named
            .filter(|(dir, _)| f.missing.contains_key(dir))
            .map(|(_, child)| child)
            .collect();
        for ino in named {
            let Some(i) = f.inodes.get_mut(&ino).filter(|i| i.nlink == 0) else {
                continue;
            };
            let mut new = *i;
            new.nlink = if i.is_dir() { 2 } else { 1 };
            let done = self.step(id, log, &mut |v| v.put_inode(ino, &mut new))?;
            if done.is_none() {
                return Ok(false);
            }
            *i = new;
        }
        Ok(true)
    }

    /// Only the item: what nothing maps after that is a leak. This mapping can be
    /// wrong and lead to something else. (But a new tree has its own references.)
    fn delete_file_item(&mut self, k: &Key) -> Result<()> {
        let new = self.store.is_in_new_tree();
        let item = match new {
            true => self.store.get(SV, k)?,
            false => None,
        };
        self.store.delete(SV, k)?;
        item.map_or(Ok(()), |v| self.drop_item_data(k, &v))
    }

    /// What is gone of a subvolume, as its old tree tells it.
    #[inline(never)]
    pub(super) fn losses_of(&mut self, from: &Source<'_>) -> Result<Losses> {
        let items = self.salvage_batch(from, &Key::MIN, usize::MAX)?;
        let mut f = self.files_of(&items)?;
        drop(items);
        let mut out = Losses {
            no_root: !f.inodes.contains_key(&ROOT_INO),
            ..Losses::default()
        };
        let log = &mut out.files;
        for (ino, rest) in core::mem::take(&mut f.missing) {
            let of = |a: u8, b: u8| rest.keys.iter().any(|k| k.ty == a || k.ty == b);
            let g = GoneInode {
                file: of(T_EXTENT_DATA, T_EXTENT_DATA),
                directory: of(T_DIR_INDEX, T_DIR_HASH),
                blocks: rest.blocks,
                ..GoneInode::default()
            };
            if ino != ROOT_INO {
                log.gone.insert(ino, g);
            }
        }
        let index = f.index.iter().map(|(k, e)| (k.0, e.0, e.1, &e.2));
        let hashes = f.hashes.iter().map(|h| (h.0, h.2.ino, h.2.ty, &h.2.name));
        for (dir, child, ty, name) in index.chain(hashes) {
            if f.is_there(child) || child == ROOT_INO {
                continue;
            }
            let g = log.gone.entry(child).or_default();
            g.directory |= ty == file_type(S_IFDIR);
            g.file |= ty != file_type(S_IFDIR);
            g.names.insert((dir, name.clone()));
        }
        for n in f.refs.keys().filter(|n| !f.is_there(n.2)) {
            if let Some(g) = log.gone.get_mut(&n.2) {
                g.names.insert((n.0, n.3.clone()));
            }
        }
        let mut xattrs: BTreeMap<u64, u64> = BTreeMap::new();
        for (ino, ..) in &f.xattrs {
            *xattrs.entry(*ino).or_default() += 1;
        }
        for (&ino, i) in f.inodes.iter().filter(|(_, i)| i.nlink > 0) {
            let blocks = f.blocks.get(&ino).copied().unwrap_or(0);
            if i.mode & S_IFMT == S_IFLNK && !f.blocks.contains_key(&ino) {
                let g = log.gone.entry(ino).or_default();
                g.symlink = true;
                let names = all_names(&f).filter(|n| n.1 == ino);
                g.names
                    .extend(names.map(|(dir, _, name)| (dir, name.to_vec())));
                continue;
            }
            if i.blocks > blocks {
                log.lost_blocks.push((ino, i.blocks - blocks));
            }
            let found = xattrs.get(&ino).copied().unwrap_or(0);
            if i.xattr_count > found {
                log.lost_xattrs.push((ino, i.xattr_count - found));
            }
        }
        Ok(out)
    }

    /// Symbolic links without a target go, with their names. In a new tree, where the
    /// names are made anew, they are only returned.
    #[inline(never)]
    fn remove_empty_links(
        &mut self,
        id: u64,
        how: How,
        f: &mut Files,
        log: &mut FilesLog,
    ) -> Result<BTreeSet<u64>> {
        let mut gone = BTreeSet::new();
        let empty: Vec<u64> = f
            .inodes
            .iter()
            .filter(|(ino, i)| {
                i.mode & S_IFMT == S_IFLNK
                    && i.nlink != 0
                    && !f.blocks.contains_key(ino)
                    && !f.odd.contains(ino)
            })
            .map(|(&ino, _)| ino)
            .collect();
        let mut places: BTreeMap<u64, LinkPlaces> = BTreeMap::new();
        places.extend(empty.into_iter().map(|ino| (ino, LinkPlaces::default())));
        for (&at, e) in &f.index {
            if let Some(p) = places.get_mut(&e.0) {
                p.index.push(at);
            }
        }
        for h in &f.hashes {
            if let Some(p) = places.get_mut(&h.2.ino) {
                p.hashes.push(h.clone());
            }
        }
        for (n, &k) in &f.refs {
            if let Some(p) = places.get_mut(&n.2) {
                p.refs.push(k);
            }
        }
        for (
            ino,
            LinkPlaces {
                index,
                hashes,
                refs,
            },
        ) in places
        {
            if how != How::NewTree && f.names_hidden {
                log.refused.push(format!(
                    "subvolume {id}: inode {ino} is a symbolic link that lost its target: left alone, as an item that may hold its name cannot be read"
                ));
                continue;
            }
            let done = self.step(id, log, &mut |v| {
                if how != How::NewTree {
                    for &(dir, i) in &index {
                        v.store.delete(SV, &Key::new(dir, T_DIR_INDEX, i))?;
                    }
                    for (dir, at, e) in &hashes {
                        v.take_hash_entry(*dir, *at, e)?;
                    }
                    for k in &refs {
                        v.store.delete(SV, k)?;
                    }
                }
                let mut i = v.inode(ino)?;
                i.nlink = 0;
                v.put_inode(ino, &mut i)?;
                v.store.mark_set(id, ino)
            })?;
            if done.is_none() {
                continue;
            }
            let g = log.gone.entry(ino).or_default();
            g.symlink = true;
            g.names.extend(
                index
                    .iter()
                    .filter_map(|k| f.index.get(k).map(|e| (k.0, e.2.clone()))),
            );
            g.names
                .extend(hashes.into_iter().map(|(dir, _, e)| (dir, e.name)));
            gone.insert(ino);
        }
        if how != How::NewTree && !gone.is_empty() {
            f.index.retain(|_, e| !gone.contains(&e.0));
            f.hashes.retain(|h| !gone.contains(&h.2.ino));
            f.refs.retain(|n, _| !gone.contains(&n.2));
        }
        Ok(gone)
    }

    /// Attributes that a search does not find, because an item before them is gone or
    /// lost its flag.
    #[inline(never)]
    fn rechain_xattrs(&mut self, id: u64, f: &Files, log: &mut FilesLog) -> Result<()> {
        let mut n = BTreeMap::new();
        let mut found: BTreeSet<(u64, &[u8])> = BTreeSet::new();
        for (ino, at, name) in &f.xattrs {
            let k = Key::new(*ino, T_XATTR, *at);
            if !f.inodes.contains_key(ino)
                || f.on_chain(k, self.xattr_hash(name)?) && found.insert((*ino, name))
            {
                continue;
            }
            let done = self.step(id, log, &mut |v| {
                // (Something in its chain can be damaged.)
                unless_damaged(v.rechain_xattr(k, name))
            })?;
            match done.flatten().map(|d| d.unwrap_or(true)) {
                Some(true) => *n.entry(*ino).or_insert(0u64) += 1,
                Some(false) => log.lost.push(format!(
                    "subvolume {id}: inode {ino}: an old value of the attribute {}, which was there twice, was removed",
                    shown(name, *at, self.selected_is_encrypted())
                )),
                None => {}
            }
        }
        for (ino, n) in n {
            log.acts.push(format!(
                "subvolume {id}: inode {ino}: {n} attributes that could not be found are in their places again"
            ));
        }
        Ok(())
    }

    /// Items with hashes that have no entry, and that nothing goes through.
    fn remove_empty_items(&mut self, id: u64, f: &Files, log: &mut FilesLog) -> Result<()> {
        let mut n = 0;
        for k in f
            .empty
            .iter()
            .filter(|k| f.inodes.contains_key(&k.objectid))
        {
            let done = self.step(id, log, &mut |v| {
                // (By now something can have been put into it.)
                let empty = v.store.get(SV, k)?.is_some_and(|b| b.len() == 1);
                Ok(empty && v.store.delete(SV, k)?)
            })?;
            n += u64::from(done == Some(true));
        }
        if n > 0 {
            log.acts
                .push(format!("subvolume {id}: removed {n} items without entries"));
        }
        Ok(())
    }

    /// Links, attributes, mapped blocks, and marks for what is written behind the
    /// end. A number that depends on an item that cannot be read stays.
    #[inline(never)]
    fn settle_counts(&mut self, id: u64, log: &mut FilesLog) -> Result<()> {
        let f = self.read_files()?;
        let marked = self.store.all_marks(id)?;
        let mut names: BTreeMap<u64, u32> = BTreeMap::new();
        let mut subdirs: BTreeMap<u64, u32> = BTreeMap::new();
        let working = self.working_names(&f)?;
        // References that stay without a name that works count as links: or else the
        // file goes with the last one that does.
        let mut waiting: BTreeMap<u64, u32> = BTreeMap::new();
        for n in f.refs.keys().filter(|n| !working.contains_key(*n)) {
            if log.left_out > 0 || f.may_have_name(n.0) {
                *waiting.entry(n.2).or_default() += 1;
            }
        }
        for ((dir, _, child, _), ty) in working {
            *names.entry(child).or_default() += 1;
            if f.is_dir(child) || !f.inodes.contains_key(&child) && ty == file_type(S_IFDIR) {
                *subdirs.entry(dir).or_default() += 1;
            }
        }
        let mut xattrs: BTreeMap<u64, u64> = BTreeMap::new();
        for (ino, ..) in &f.xattrs {
            *xattrs.entry(*ino).or_default() += 1;
        }
        let filled = f.filled();
        for (&ino, i) in &f.inodes {
            let deleted = i.nlink == 0 && marked.contains(&ino);
            let mut links = names.get(&ino).copied().unwrap_or(0);
            if i.is_dir() {
                // (A mark on a live one is a mistake: see `settle_marks`.)
                let live = ino == ROOT_INO || links > 0 || filled.contains(&ino);
                links = match deleted && !live {
                    true => 0,
                    false => 2 + subdirs.get(&ino).copied().unwrap_or(0),
                };
            }
            // One that has no name now can have one in an item that cannot be read,
            // or found no place in /lost+found: then it must not look deleted.
            let more = waiting.get(&ino).copied().unwrap_or(0);
            let unsure = f.names_hidden || links == 0 && !deleted || more > 0;
            let mut new = *i;
            new.nlink = match unsure {
                true if i.is_dir() || deleted => links.max(i.nlink),
                true => (links + more).max(i.nlink),
                false => links,
            };
            if !f.odd.contains(&ino) {
                new.xattr_count = xattrs.get(&ino).copied().unwrap_or(0);
                new.blocks = f.blocks.get(&ino).copied().unwrap_or(0);
                let most = match i.mode & S_IFMT {
                    S_IFREG => MAX_INLINE as u64,
                    S_IFLNK => crate::format::items::inode::MAX_TARGET,
                    _ => 0,
                };
                // (The content says how long it is, and nothing of it is missing.)
                if let Some(&Some(len)) = f.content.get(&ino)
                    && !marked.contains(&ino)
                    && len <= most
                {
                    new.size = len;
                }
            }
            let tail = i.mode & S_IFMT == S_IFREG
                && !marked.contains(&ino)
                && f.written
                    .get(&ino)
                    .is_some_and(|&end| end > end_of_blocks(i.size));
            self.write_counts(id, ino, i, new, tail, log)?;
        }
        Ok(())
    }

    fn write_counts(
        &mut self,
        id: u64,
        ino: u64,
        old: &InodeItem,
        new: InodeItem,
        tail: bool,
        log: &mut FilesLog,
    ) -> Result<()> {
        let k = Key::new(ino, T_INODE, 0);
        let raw = self.store.get(SV, &k)?.ok_or(NxfsError::Corrupted)?;
        // (As it is read, some of it is corrected already.)
        let mut fixed = old.corrected();
        let now = self.store.txn_gen();
        if !(1..=now).contains(&fixed.last_txn) || fixed.last_txn < fixed.generation {
            fixed.last_txn = now;
        }
        // (It is a part of what the file is called outside, so it stays if it can be.)
        if !(1..=now).contains(&fixed.generation) {
            fixed.generation = fixed.last_txn;
        }
        if fixed.mode & S_IFMT != S_IFDIR {
            fixed.rdev &= u64::from(u32::MAX);
        }
        let odd = fixed.encode()[..INODE_KNOWN] != raw[..INODE_KNOWN];
        let wrong =
            (old.nlink, old.xattr_count, old.blocks) != (new.nlink, new.xattr_count, new.blocks);
        let size = new.size != old.size;
        if size {
            fixed.size = new.size;
        }
        if !odd && !wrong && !tail && !size {
            return Ok(());
        }
        let mut item = InodeItem {
            nlink: new.nlink,
            xattr_count: new.xattr_count,
            blocks: new.blocks,
            ..fixed
        };
        let done = self.step(id, log, &mut |v| {
            if tail {
                v.store.mark_set(id, ino)?;
            }
            match odd || wrong || size {
                true => v.put_inode(ino, &mut item),
                false => Ok(()),
            }
        })?;
        if done.is_none() {
            return Ok(());
        }
        if odd {
            log.acts.push(format!(
                "subvolume {id}: inode {ino}: numbers outside their range corrected"
            ));
        }
        if size {
            log.acts.push(format!(
                "subvolume {id}: inode {ino}: size {} -> {}, the length of its content",
                old.size, new.size
            ));
        }
        if tail {
            log.acts.push(format!(
                "subvolume {id}: inode {ino}: marked, as something is written behind its end"
            ));
        }
        if wrong {
            log.acts.push(format!(
                "subvolume {id}: inode {ino}: nlink {} -> {}, xattr_count {} -> {}, blocks {} -> {}",
                old.nlink, new.nlink, old.xattr_count, new.xattr_count, old.blocks, new.blocks
            ));
            // (What is being deleted needs neither.)
            if new.nlink > 0 && old.blocks > new.blocks {
                log.lost_blocks.push((ino, old.blocks - new.blocks));
            }
            if new.nlink > 0 && old.xattr_count > new.xattr_count {
                log.lost_xattrs
                    .push((ino, old.xattr_count - new.xattr_count));
            }
        }
        Ok(())
    }
}

/// Where a symbolic link has its names.
#[derive(Default)]
struct LinkPlaces {
    index: Vec<(u64, u64)>,
    hashes: Vec<(u64, u64, HashEntry)>,
    refs: Vec<Key>,
}

/// All names, from all three places: folder, inode, name.
fn all_names(f: &Files) -> impl Iterator<Item = (u64, u64, &[u8])> {
    let index = f.index.iter().map(|(k, e)| (k.0, e.0, e.2.as_slice()));
    let hashes = f.hashes.iter();
    let hashes = hashes.map(|h| (h.0, h.2.ino, h.2.name.as_slice()));
    let refs = f.refs.keys().map(|n| (n.0, n.2, n.3.as_slice()));
    index.chain(hashes).chain(refs)
}

fn note_ref(f: &mut Files, k: Key, name: Name) {
    if let Some(first) = f.refs.get(&name).copied() {
        // (The one in the first place stays.)
        f.spare_refs.push((k.max(first), name));
    } else {
        f.refs.insert(name, k);
    }
}
