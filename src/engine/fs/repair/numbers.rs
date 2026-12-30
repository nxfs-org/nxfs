// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::{is_inode, is_subvol};
use crate::format::{END_INODE, END_SUBVOL};

/// The largest numbers that something in a subvolume uses.
#[derive(Default)]
struct InUse {
    ino: u64,
    /// Index in a folder, by folder.
    index: BTreeMap<u64, u64>,
    /// `next index` of each folder.
    next: BTreeMap<u64, u64>,
}

impl InUse {
    /// (A number outside of its range is damage, and not in use.)
    fn inode(&mut self, n: u64) {
        if is_inode(n) {
            self.ino = self.ino.max(n);
        }
    }

    fn entry(&mut self, dir: u64, index: u64, ino: u64) {
        self.inode(ino);
        if crate::format::items::names::is_index(index) {
            let max = self.index.entry(dir).or_default();
            *max = index.max(*max);
        }
    }

    fn item(&mut self, k: &Key, v: &[u8]) -> Result<()> {
        self.inode(k.objectid);
        match k.ty {
            T_INODE => {
                if let Some(i) = but_no_mem(InodeItem::decode(v))?
                    && i.is_dir()
                {
                    self.next.insert(k.objectid, i.next_index);
                }
            }
            T_PENDING => self.inode(k.offset),
            T_DIR_INDEX => {
                let ino = but_no_mem(decode_index(v))?.map_or(0, |e| e.0);
                self.entry(k.objectid, k.offset, ino);
            }
            T_DIR_HASH => {
                for e in but_no_mem(decode_hash(v))?.map_or_else(Vec::new, |h| h.1) {
                    self.entry(k.objectid, e.index, e.ino);
                }
            }
            T_INODE_REF => {
                for (index, _) in but_no_mem(decode_refs(v))?.unwrap_or_default() {
                    self.entry(k.offset, index, k.offset);
                }
            }
            T_INODE_EXTREF => {
                for (dir, index, _) in but_no_mem(decode_extrefs(v))?.unwrap_or_default() {
                    self.entry(dir, index, dir);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl<D: BlockDevice> Volume<D> {
    /// Before anything new is made, each number that is given out next is raised above
    /// all that are in use (REPAIR 3, step 4): a new thing would get the number of an
    /// old one, or what is left of it.
    #[inline(never)]
    pub(super) fn raise_numbers(&mut self, off: &OffLimits, log: &mut RepairLog) -> Result<()> {
        self.raise_next_subvol(log)?;
        self.correct_odd_fields(log)?;
        self.raise_last_snapshots(log)?;
        for (id, flags) in self.subvol_entries()? {
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0 || off.contains(id) {
                continue;
            }
            let raised = self.raise_numbers_in(id, !off.odd.damaged.contains(&id))?;
            log.actions.extend(raised);
            if self.next_ino_of(id)? == END_INODE {
                log.refused
                    .push(format!("subvolume {id}: no number is left for a new file"));
            }
        }
        Ok(())
    }

    fn raise_next_subvol(&mut self, log: &mut RepairLog) -> Result<()> {
        let mut last = 0;
        let mut see = |id: u64| {
            if is_subvol(id) {
                last = last.max(id);
            }
        };
        for (k, _) in self
            .store
            .range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)?
        {
            see(k.objectid);
        }
        // (Also of one that was deleted long ago, and shared its nodes and data.)
        self.store
            .range_visit(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX, |k, v| {
                if let Some(item) = but_no_mem(ExtentItem::decode(k, v))? {
                    see(item.backref.owner());
                }
                Ok(true)
            })?;
        let old = self.store.peek_next_subvol_id();
        let first = last.max(FIRST_SUBVOL) + 1;
        let right = (first..=END_SUBVOL).contains(&old);
        if !right {
            self.txn_now(Class::Freeing, |v| v.store.set_next_subvol_id(first))?;
            log.actions.push(format!(
                "the next subvolume would have been {old}, and {last} is in use: it is {first} now"
            ));
        }
        if self.store.peek_next_subvol_id() == END_SUBVOL {
            log.refused
                .push("no number is left for a new subvolume".into());
        }
        Ok(())
    }

    /// `last_snapshot` says which preallocated blocks may be written in place. If it
    /// is too low, a snapshot changes; if it is not possible, nothing can be
    /// said, and that of the commit forbids it for all (REPAIR 2).
    fn raise_last_snapshots(&mut self, log: &mut RepairLog) -> Result<()> {
        let now = self.store.generation();
        let mut all: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        let mut born: Vec<(u64, u64)> = Vec::new();
        for (id, flags) in self.subvol_entries()? {
            let sv = self.subvol_item(id)?;
            if flags & SUBVOL_DELETING == 0 && sv.parent != 0 {
                let birth = sv.parent_generation.min(now);
                born.extend([(id, birth), (sv.parent, birth)]);
            }
            all.insert(id, (sv.last_snapshot, 0));
        }
        for (id, birth) in born {
            if let Some(e) = all.get_mut(&id) {
                e.1 = e.1.max(birth);
            }
        }
        let wrong: Vec<(u64, u64, u64)> = all
            .into_iter()
            .filter(|(_, (is, least))| is < least || *is > now)
            .map(|(id, (is, least))| (id, is, if is > now { now } else { least }))
            .collect();
        if wrong.is_empty() {
            return Ok(());
        }
        self.txn_now(Class::Freeing, |v| {
            for &(id, _, new) in &wrong {
                v.edit_subvol(id, |sv| sv.last_snapshot = new)?;
            }
            Ok(())
        })?;
        for (id, is, new) in wrong {
            log.actions.push(format!(
                "subvolume {id}: the number of its last snapshot was {is}: it is {new} now"
            ));
        }
        Ok(())
    }

    /// Fields outside of their range that hide nothing get a value that is right for
    /// every reader (REPAIR 3, step 4). What an encrypted subvolume must not show or
    /// have is for `close_subvols` and `repair_basic`.
    fn correct_odd_fields(&mut self, log: &mut RepairLog) -> Result<()> {
        let mut odd = Vec::new();
        for (id, _) in self.subvol_entries()? {
            let key = Key::new(id, T_SUBVOL, 0);
            let Some(old) = self.store.get(ROOT_TREE, &key)? else {
                continue;
            };
            let mut item = old.clone();
            let mut fields = Vec::new();
            while let Some((field, new)) = self.without_odd_field(id, &item)? {
                item = new;
                fields.push(field);
            }
            if !fields.is_empty() {
                odd.push((key, item, fields.join(", ")));
            }
        }
        if odd.is_empty() {
            return Ok(());
        }
        self.txn_now(Class::Freeing, |v| {
            for (key, item, _) in &odd {
                v.store.insert(ROOT_TREE, *key, item)?;
            }
            Ok(())
        })?;
        for (key, _, fields) in odd {
            log.actions.push(format!(
                "subvolume {}: wrong value in its item, set to one that is possible: {fields}",
                key.objectid
            ));
        }
        Ok(())
    }

    /// The first odd field of `item` that can be put right here, and the item with
    /// another value there.
    fn without_odd_field(
        &mut self,
        id: u64,
        item: &[u8],
    ) -> Result<Option<(&'static str, Vec<u8>)>> {
        let vol = self.store.item_volume();
        let now = self.store.generation();
        let Ok(old) = SubvolRef::parse(item) else {
            return Ok(None);
        };
        // (`repair_basic` takes flag 5 from an encrypted one; no other field hides behind it.)
        let mut asked = try_vec_from_slice(item)?;
        if old.flags() & SUBVOL_F_ENCRYPTED != 0 {
            let mut m = SubvolMut::over(&mut asked).map_err(|_| NxfsError::Corrupted)?;
            m.set_flags(old.flags() & !SUBVOL_BASIC);
        }
        let Some(field) = SubvolRef::parse(&asked)?.odd_field(&vol) else {
            return Ok(None);
        };
        let field = field.trim_start_matches("subvolume: ");
        let mut new = try_vec_from_slice(item)?;
        if field == "name" {
            let name = self.free_subvol_name(&format!("subvolume-{id}"))?;
            new = SubvolRef::parse(item)?
                .renamed(&name)
                .ok_or(NxfsError::Corrupted)?;
        }
        let birth = old.birth();
        let mut m = SubvolMut::over(&mut new).map_err(|_| NxfsError::Corrupted)?;
        match field {
            "name" => {}
            "number of birth" => {
                m.set_birth(birth.clamp(1, now.max(1)));
            }
            "creation time" => {
                m.set_created_nanos(0);
            }
            // (That of the commit forbids to write in place whatever may be shared.)
            "last snapshot" => {
                m.set_last_snapshot(now);
            }
            "inode with unfinished work" => {
                m.set_pending_ino(0);
            }
            "parent" => {
                m.set_parent(0);
            }
            "flag that no feature of the volume explains" => {
                m.set_flags(old.flags() & !SUBVOL_NEEDS);
            }
            _ => return Ok(None),
        }
        Ok((new != item).then_some((field, new)))
    }

    /// `next_ino` of subvolume `id` and, if it is `whole`, `next index` of its
    /// folders. (Else the folders are put right in the new tree.)
    fn raise_numbers_in(&mut self, id: u64, whole: bool) -> Result<Vec<String>> {
        let mut used = InUse::default();
        self.walk_past_damage(
            id,
            &mut BTreeSet::new(),
            &mut |_, n, _| {
                if let super::super::super::node::Body::Leaf(items) = &n.body {
                    for (k, v) in items {
                        used.item(k, v)?;
                    }
                }
                Ok(())
            },
            &mut Vec::new(),
        )?;
        let mut low = Vec::new();
        for (&dir, &next) in used.next.iter().filter(|_| whole) {
            let first = used.index.get(&dir).map_or(FIRST_INDEX, |i| i + 1);
            if next < first {
                low.push((dir, next, first));
            }
        }
        let old = self.next_ino_of(id)?;
        let first = used.ino.max(ROOT_INO) + 1;
        let wrong = !(first..=END_INODE).contains(&old);
        if !wrong && low.is_empty() {
            return Ok(Vec::new());
        }
        let selected = self.store.selected();
        self.store.select_subvol(id)?;
        let r = self.txn_now(Class::Giving, |v| {
            if wrong {
                v.set_next_ino(id, first)?;
            }
            for &(dir, _, first) in &low {
                let mut d = v.inode(dir)?;
                d.next_index = first;
                v.put_inode(dir, &mut d)?;
            }
            Ok(())
        });
        self.store.select_subvol(selected)?;
        r?;
        let mut raised = Vec::new();
        if wrong {
            raised.push(format!(
                "subvolume {id}: the counter for new inodes was {old}, but there is an inode {}: raised to {first}",
                used.ino
            ));
        }
        raised.extend(low.into_iter().map(|(dir, next, first)| {
            format!("subvolume {id}: directory {dir}: raised next_index {next} -> {first}")
        }));
        Ok(raised)
    }

    fn next_ino_of(&mut self, id: u64) -> Result<u64> {
        if !self.store.is_encrypted_tree(id) {
            return Ok(self.subvol_item(id)?.next_ino);
        }
        let v = self.store.get(id, &Key::new(0, T_CRYPT_META, 0))?;
        Ok(CryptMetaItem::decode(&v.unwrap_or_default())?.next_ino)
    }

    fn set_next_ino(&mut self, id: u64, next: u64) -> Result<()> {
        if !self.store.is_encrypted_tree(id) {
            return self.edit_subvol(id, |sv| sv.next_ino = next);
        }
        let key = Key::new(0, T_CRYPT_META, 0);
        let v = self.store.get(id, &key)?.unwrap_or_default();
        let mut meta = CryptMetaItem::decode(&v)?;
        meta.next_ino = next;
        self.store.insert(id, key, &meta.encode_over(v)?)
    }
}
