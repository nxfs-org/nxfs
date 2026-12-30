// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;
use crate::format::items::extent::check_creator;

/// "257", "257 or 260"
pub(super) fn any_of(ids: &[u64]) -> String {
    let ids: Vec<String> = ids.iter().map(|id| format!("{id}")).collect();
    ids.join(" or ")
}

fn trace_of(id: u64) -> String {
    format!("traces of an encrypted subvolume {id}, but")
}

impl<D: BlockDevice> Volume<D> {
    /// Find the encrypted roots repair must leave alone. A damaged one that
    /// is unlocked is locked meanwhile, so that no step, reclamation
    /// included, works on a tree it cannot fully read.
    #[inline(never)]
    pub(super) fn find_off_limits(
        &mut self,
        off: &mut OffLimits,
        log: &mut RepairLog,
    ) -> Result<()> {
        let subvols: BTreeMap<u64, u32> = self.subvol_entries()?.into_iter().collect();
        for (&id, flags) in &subvols {
            if flags & SUBVOL_F_ENCRYPTED == 0 {
                continue;
            }
            let why = if flags & SUBVOL_DELETING != 0 {
                off.deleting.insert(id);
                continue;
            } else if !self.store.is_root_unlocked(id) {
                "locked"
            } else if self.encrypted_root_is_whole(id)? {
                continue;
            } else {
                if let Some(keys) = self.store.park_root(id) {
                    off.parked.push((id, keys));
                }
                "damaged"
            };
            off.kept.insert(id);
            log.refused.push(format!(
                "encrypted subvolume {id} is {why}: not repaired, and no leaked space that may be its is freed on this volume"
            ));
        }
        self.find_lost_roots(&subvols, off)?;
        for id in &off.lost {
            let what = match off.others_than(*id) {
                others if others.is_empty() => format!("--drop-tree={id} gives it up"),
                others => format!(
                    "This can be data of the encrypted subvolume {}, with a wrong number: unlock it, or give it up, and repair again",
                    any_of(&others)
                ),
            };
            log.refused.push(format!(
                "{} no subvolume marked as one: no leaked space that may be its is freed on this volume. {what}",
                trace_of(*id)
            ));
        }
        Ok(())
    }

    /// After a salvage: all trees can be read now, so more extents have a user. What is
    /// no trace any more has no line either. (Its line is only emptied: the caller goes by
    /// the numbers of the others.)
    pub(super) fn find_lost_roots_again(
        &mut self,
        off: &mut OffLimits,
        log: &mut RepairLog,
    ) -> Result<()> {
        if off.only_extents.is_empty() {
            return Ok(());
        }
        let before = core::mem::take(&mut off.lost);
        off.only_extents.clear();
        let subvols = self.subvol_entries()?.into_iter().collect();
        self.find_lost_roots(&subvols, off)?;
        for id in before.difference(&off.lost) {
            let line = trace_of(*id);
            let lines = log.refused.iter_mut();
            lines
                .filter(|l| l.starts_with(&line))
                .for_each(String::clear);
        }
        Ok(())
    }

    /// The root node of `id` can be read, and it is that of a plain tree.
    fn has_plain_root(&mut self, id: u64) -> Result<bool> {
        let Some(item) = self.store.get(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))? else {
            return Ok(false);
        };
        let kind = unless_damaged(self.store.kind_of_root(id, &item))?.flatten();
        Ok(kind == Some(NODE_PLAIN))
    }

    /// The mark of an encrypted subvolume, or its whole item, may be lost:
    /// look for key slots and keyed data that nothing accounts for.
    #[inline(never)]
    fn find_lost_roots(&mut self, subvols: &BTreeMap<u64, u32>, off: &mut OffLimits) -> Result<()> {
        // (Those that are left alone anyway are no news.)
        let kept = off.kept.clone();
        let marked = |id: &u64| {
            kept.contains(id)
                || subvols
                    .get(id)
                    .is_some_and(|flags| flags & SUBVOL_F_ENCRYPTED != 0)
        };
        for (k, _) in self
            .store
            .range(ROOT_TREE, Key::MIN, Key::MAX, usize::MAX)?
        {
            if k.ty != T_CRYPT_ROOT || marked(&k.objectid) || !off.lost.insert(k.objectid) {
                continue;
            }
            // Its tree may still be the encrypted one, which cannot be read. (Not if its
            // root node says that it is a plain one: then a damaged node can be salvaged.)
            if subvols.contains_key(&k.objectid)
                && !self.has_plain_root(k.objectid)?
                && unless_damaged(self.store.walk(k.objectid, &mut |_, _| Ok(())))?.is_none()
            {
                off.kept.insert(k.objectid);
            }
        }
        // A damaged tree here (extent tree, or a subvolume's) also stops the
        // preflight, or is salvaged: then every trace counts.
        let extents = match self
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)
        {
            Err(NxfsError::Corrupted) => {
                off.unknown = true;
                return Ok(());
            }
            r => r?,
        };
        // A subvolume without key slots whose tree reads as a plain one is
        // just that, whatever an extent says.
        let mut plain = BTreeSet::new();
        for &id in subvols.keys() {
            if !marked(&id)
                && !off.lost.contains(&id)
                && unless_damaged(self.store.walk(id, &mut |_, _| Ok(())))?.is_some()
            {
                plain.insert(id);
            }
        }
        let mut keyed: Vec<(u64, u64, u64)> = Vec::new();
        for (k, v) in extents {
            let Some(item) = but_no_mem(ExtentItem::decode(&k, &v))?.filter(|_| k.ty == T_EXTENT)
            else {
                continue;
            };
            let id = item.backref.owner();
            let trace = match item.backref {
                BackRef::Encrypted { .. } => {
                    (FIRST_SUBVOL..1 << 47).contains(&id) && !marked(&id) && !plain.contains(&id)
                }
                // (Plain ones are left of many a subvolume that is gone.)
                BackRef::Meta { .. } => {
                    (FIRST_SUBVOL..1 << 47).contains(&id)
                        && !marked(&id)
                        && !subvols.contains_key(&id)
                        && self.store.may_be_encrypted_node(k.objectid)?
                }
                BackRef::Data { .. } => false,
            };
            if trace {
                keyed.push((k.objectid, k.objectid.saturating_add(k.offset), id));
            }
        }
        if keyed.is_empty() {
            return Ok(());
        }
        let used = match self.in_use(off) {
            Err(NxfsError::Corrupted) => RangeSet::default(),
            r => r?,
        };
        for (s, e, id) in keyed {
            // Mapped by a tree that can be read: only the owner is wrong.
            if used.first_overlap(s, e).is_none() && off.lost.insert(id) {
                off.only_extents.insert(id);
            }
        }
        Ok(())
    }

    /// Correct the item of every extent that a readable tree uses but that does
    /// not fit it: owner, generation and flags (REPAIR 3, step 3). Later steps, a
    /// delete above all, go by them; scrub and a rebuild know the current copies
    /// of an encrypted node by its generation. An extent that names a root which
    /// cannot be read is left alone, since both may claim it, and so is one that
    /// is used as a node and as data.
    #[inline(never)]
    pub(super) fn repair_owners(&mut self, off: &OffLimits, log: &mut RepairLog) -> Result<()> {
        let users = self.gather_users(off)?;
        let complete = off.view_complete() && !users.unread;
        let encrypted: BTreeSet<u64> = self
            .subvol_entries()?
            .into_iter()
            .filter(|(_, flags)| flags & SUBVOL_F_ENCRYPTED != 0)
            .map(|(id, _)| id)
            .collect();
        let mut maps = users.maps;
        maps.sort_unstable();
        let mut wrong: Vec<(Key, ExtentItem, String)> = Vec::new();
        for (k, v) in self
            .store
            .range(EXTENT_TREE, Key::MIN, Key::MAX, usize::MAX)?
        {
            if k.ty != T_EXTENT {
                continue;
            }
            let old = but_no_mem(ExtentItem::decode(&k, &v))?;
            // (One that is being deleted is not passed over: if a live file has the
            // extent, it would go with that subvolume.)
            if old.map_or(!complete, |i| off.kept.contains(&i.backref.owner())) {
                continue;
            }
            let (start, end) = (k.objectid, k.objectid.saturating_add(k.offset));
            let lo = maps.partition_point(|m| m.start < start);
            let hi = maps.partition_point(|m| m.start < end);
            let here = &maps[lo..hi];
            let node = users.nodes.range(start..end).next();
            // (Those of the volume's own trees have no items.)
            if node.is_some_and(|(_, &(owner, _))| is_volume_tree(owner)) {
                continue;
            }
            let new = match (node, here.is_empty()) {
                (Some((_, &(owner, level))), true) if k.offset == 1 => {
                    let flags = old.map_or(0, |i| i.flags & !(EXT_DATA | EXT_LZ4));
                    let pointer = users.pointers.get(&start).copied();
                    let generation = pointer.map(|p| p.0);
                    let refcount = users.parents.get(&start).copied();
                    ExtentItem {
                        refcount: old.map_or(refcount.unwrap_or(1), |i| i.refcount),
                        flags: flags | EXT_META,
                        generation: generation.or(old.map(|i| i.generation)).unwrap_or(1),
                        backref: BackRef::Meta { owner, level },
                        crc: pointer.map(|p| p.1).or(old.map(|i| i.crc)).unwrap_or(0),
                    }
                }
                (None, false) => match item_of_data(here, &encrypted, old.as_ref()) {
                    Some(item) => item,
                    None => continue,
                },
                _ => continue,
            };
            // A key that is wrong stays wrong.
            if old == Some(new) || ExtentItem::decode(&k, &new.encode()).is_err() {
                continue;
            }
            let what = match old {
                None => format!("extent {start}: its item could not be read, and was made again"),
                Some(i) if i.backref != new.backref => format!(
                    "extent {start}: owner corrected to {}, whose tree uses it",
                    new.backref.owner()
                ),
                Some(i) if i.generation != new.generation => format!(
                    "extent {start}: generation corrected to {}, as in its {}",
                    new.generation,
                    if new.is_node() { "node" } else { "mappings" }
                ),
                Some(i) if i.crc != new.crc => {
                    format!("extent {start}: CRC corrected, as in the pointer to its node")
                }
                Some(_) => format!("extent {start}: flags corrected"),
            };
            wrong.push((k, new, what));
        }
        let cost = Cost {
            extents: 1,
            ..Cost::NONE
        };
        let left = self.in_steps(Class::Freeing, &cost, &wrong, |v, (k, item, _)| {
            v.store.set_extent_item(k, item)
        })?;
        for (i, (_, _, what)) in wrong.into_iter().enumerate() {
            if left.binary_search(&i).is_err() {
                log.actions.push(what);
            }
        }
        match left.is_empty() {
            true => Ok(()),
            // (Later steps go by them.)
            false => Err(NxfsError::NoSpace),
        }
    }
}

/// The extent item that fits the mappings `maps`, which are all of its extent.
/// `old` is the one it has: what fits in it stays. `None` if they are of several
/// kinds of subvolume: nothing to go by.
pub(super) fn item_of_data(
    maps: &[Mapped],
    encrypted: &BTreeSet<u64>,
    old: Option<&ExtentItem>,
) -> Option<ExtentItem> {
    let first = maps.first()?;
    let closed = |id: u64| encrypted.contains(&id).then_some(id);
    let key_owner = closed(first.subvol);
    if maps.iter().any(|m| closed(m.subvol) != key_owner) {
        return None;
    }
    let backref = match (key_owner, old.map(|i| i.backref)) {
        (Some(subvol), _) => BackRef::Encrypted { subvol },
        // It names the first creator, which can be gone.
        (
            None,
            Some(
                b @ BackRef::Data {
                    subvol,
                    ino,
                    offset,
                },
            ),
        ) if closed(subvol).is_none() && check_creator(subvol, ino, offset).is_ok() => b,
        (None, _) => BackRef::Data {
            subvol: first.subvol,
            ino: first.ino,
            offset: first.offset,
        },
    };
    let generation = maps.iter().map(|m| m.generation).min()?;
    let mut flags = old.map_or(0, |i| i.flags & !EXT_META) | EXT_DATA;
    if maps.iter().all(|m| m.lz4) {
        flags |= EXT_LZ4;
    } else if !maps.iter().any(|m| m.lz4) {
        flags &= !EXT_LZ4;
    }
    Some(ExtentItem {
        refcount: old.map_or(maps.len() as u64, |i| i.refcount),
        flags,
        generation: old.map_or(generation, |i| i.generation.min(generation)),
        backref,
        crc: 0,
    })
}
