// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Marks of unfinished work that are a mistake (after damage), before
    /// anything goes by them (REPAIR 3, step 5): one of an inode that does not
    /// exist is removed. An inode without links is deleted only if nothing leads
    /// to it (`judge_marks`); one that is live keeps its mark only for what is
    /// written behind its end. `false`: some may be a mistake, but the item that
    /// would tell cannot be read. Then nothing may be reclaimed.
    #[inline(never)]
    pub(super) fn settle_marks(&mut self, off: &OffLimits, log: &mut RepairLog) -> Result<bool> {
        let mut sure = true;
        for (id, flags) in self.subvol_entries()? {
            let encrypted = flags & SUBVOL_F_ENCRYPTED != 0;
            if flags & (SUBVOL_DELETING | SUBVOL_RECEIVING) != 0
                || off.contains(id)
                || encrypted && !self.store.is_root_unlocked(id)
            {
                continue;
            }
            let marks = self.store.all_marks(id)?;
            // The flag, also that of an encrypted one, says whether there are any.
            if marks.is_empty() != (flags & SUBVOL_WORK == 0) {
                self.txn_now(Class::Freeing, |v| v.store.work_flag(id, !marks.is_empty()))?;
                log.actions.push(format!(
                    "subvolume {id}: its flag for unfinished work was wrong, {} marks found",
                    marks.len()
                ));
            }
            if marks.is_empty() {
                continue;
            }
            for (ino, judged) in self.judge_marks(id, &marks, off)? {
                let why = match judged {
                    Mark::Deleted | Mark::Tail { linked: true } => continue,
                    Mark::Tail { linked: false } => {
                        // The true count is set with the names. Until then nothing
                        // may take this file for a deleted one.
                        self.txn_now(Class::Freeing, |v| v.link_again(id, ino))?;
                        log.actions.push(format!(
                            "subvolume {id}: inode {ino} is marked as deleted, but is not: kept"
                        ));
                        continue;
                    }
                    Mark::Missing => "the inode is missing",
                    Mark::Live => "the inode is not deleted, and nothing is behind its end",
                    Mark::Unsure => {
                        sure = false;
                        let what = format!(
                            "subvolume {id}: the deletion mark of inode {ino} may be a mistake, as its own item, or one that may hold its name, cannot be read: both left alone, and nothing deleted was reclaimed. A read-write mount may delete the inode"
                        );
                        if !log.refused.contains(&what) {
                            log.refused.push(what);
                        }
                        continue;
                    }
                };
                self.txn_now(Class::Freeing, |v| v.store.mark_clear(id, ino))?;
                log.actions.push(format!(
                    "subvolume {id}: removed a stray mark of pending work ({ino}): {why}"
                ));
            }
        }
        Ok(sure)
    }

    /// Give inode `ino` of subvolume `id` a link count that is not 0.
    fn link_again(&mut self, id: u64, ino: u64) -> Result<()> {
        let k = Key::new(ino, T_INODE, 0);
        let old = self.store.get(id, &k)?.ok_or(NxfsError::Corrupted)?;
        let mut i = InodeItem::decode(&old)?;
        i.nlink = 1;
        self.store.insert_over(id, k, &i.encode(), INODE_KNOWN)
    }

    /// The marked inodes of subvolume `id` that have no links.
    pub(super) fn marked_as_deleted(&mut self, id: u64) -> Result<BTreeSet<u64>> {
        let mut out = BTreeSet::new();
        for ino in self.store.all_marks(id)? {
            let inode = self.store.get(id, &Key::new(ino, T_INODE, 0))?;
            if inode.is_some_and(|v| InodeItem::decode(&v).is_ok_and(|i| i.nlink == 0)) {
                out.insert(ino);
            }
        }
        Ok(out)
    }

    /// What the tree of subvolume `id` says about each inode in `inodes`
    /// that has a deletion mark. A deleted inode has no name, a deleted
    /// directory no entries, and the root is never deleted.
    #[inline(never)]
    pub(super) fn judge_marks(
        &mut self,
        id: u64,
        inodes: &BTreeSet<u64>,
        off: &OffLimits,
    ) -> Result<Vec<(u64, Mark)>> {
        let mut found: BTreeMap<u64, Marked> =
            inodes.iter().map(|&i| (i, Marked::default())).collect();
        // An item with names does not decode, or has another type now: any of them can
        // be there.
        let odd = off.odd.in_subvols.get(&id);
        let mut hidden = odd.is_some_and(|o| o.may_hide_names());
        self.store.walk(id, &mut |_, n| {
            let super::super::super::node::Body::Leaf(items) = &n.body else {
                return Ok(());
            };
            for (k, v) in items {
                let mut children: Vec<u64> = Vec::new();
                match k.ty {
                    T_DIR_INDEX => match but_no_mem(decode_index(v))? {
                        Some((child, ..)) => children.push(child),
                        None => hidden = true,
                    },
                    T_DIR_HASH => {
                        let list = but_no_mem(decode_hash(v))?;
                        hidden |= list.is_none();
                        children.extend(list.iter().flat_map(|h| &h.1).map(|e| e.ino));
                    }
                    _ => {}
                }
                for c in children {
                    if let Some(m) = found.get_mut(&c) {
                        m.named = true;
                    }
                }
                let Some(m) = found.get_mut(&k.objectid) else {
                    continue;
                };
                match k.ty {
                    T_INODE => {
                        m.exists = true;
                        match but_no_mem(InodeItem::decode(v))? {
                            Some(i) => {
                                m.linked = i.nlink != 0;
                                m.end = i.size;
                            }
                            None => m.unread = true,
                        }
                    }
                    T_DIR_INDEX => m.filled = true,
                    T_DIR_HASH => {
                        let hash = but_no_mem(decode_hash(v))?;
                        m.filled |= hash.is_none_or(|h| !h.1.is_empty());
                    }
                    // (The inode item came first.)
                    T_EXTENT_DATA => {
                        m.tail |= match but_no_mem(FileExtent::decode(v))? {
                            Some(e) => e.kind != EXT_PREALLOC && reaches_over(k, &e, m.end),
                            None => k.offset >= m.end,
                        };
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;
        Ok(found
            .into_iter()
            .map(|(ino, m)| {
                // (With links and without a name, its name is lost.)
                let live = m.linked || m.named || m.filled || ino == ROOT_INO;
                let judged = if !m.exists && ino != ROOT_INO {
                    Mark::Missing
                } else if m.unread {
                    Mark::Unsure
                } else if live && m.tail {
                    Mark::Tail { linked: m.linked }
                } else if live {
                    Mark::Live
                } else if hidden {
                    Mark::Unsure
                } else {
                    Mark::Deleted
                };
                (ino, judged)
            })
            .collect())
    }
}
