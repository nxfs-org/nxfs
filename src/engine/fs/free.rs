// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Giving space back when little or nothing is free (SPACE 5): which step may use
//! the last blocks, and extents in pieces.

use super::*;

#[cfg(test)]
std::thread_local! {
    /// Extents of more than one piece are freed in pieces, also when there is room.
    pub(crate) static TEST_ONLY_PIECES: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// Extents that were freed in part.
    pub(crate) static TEST_PIECES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(test)]
/// Whether a test wants the extent of mapping `m` to go in pieces.
fn in_pieces<D: BlockDevice>(v: &mut Volume<D>, m: &Mapping) -> Result<bool> {
    if !TEST_ONLY_PIECES.with(core::cell::Cell::get) || v.store.class() != Class::Freeing {
        return Ok(false);
    }
    let owner = v.store.key_owner();
    let (_, len, references) = v.store.mapped_extent(m, owner)?;
    Ok(references == 1 && len > 256)
}

/// What `free_from` has done.
pub(super) enum Freed {
    /// All of it. (Blocks that the inode counted.)
    All(u64),
    /// Only a piece; this transaction must do no more.
    Part(u64),
    /// Nothing: there is no room for it beside what the transaction has changed.
    Nothing,
}

pub(super) fn inode_key(ino: u64) -> Key {
    Key::new(ino, T_INODE, 0)
}

impl<D: BlockDevice> Volume<D> {
    /// Whether the next step of a deletion has room. It changes the items `keys` of
    /// the selected subvolume. In a call of class `Freeing` it may use everything if
    /// it shares no node with a snapshot and inserts nothing.
    pub(super) fn may_free(&mut self, keys: &[Key], cost: &Cost) -> Result<bool> {
        let class = self.store.class();
        if class != Class::Freeing {
            return Ok(self.store.may(class, cost));
        }
        if self.store.may(Class::Giving, cost) {
            return Ok(true);
        }
        self.may_change_with_last(keys, cost)
    }

    /// Whether the items `keys` can be changed with the last blocks: only if nothing is
    /// inserted and no node on their paths is shared with a snapshot, so that each copied
    /// node takes the place of one that becomes free. A change that gives nothing back
    /// asks for this at once: what it would take between R1 and R2 is kept for promised
    /// work and deletions (SPACE 5).
    pub(super) fn may_change_with_last(&mut self, keys: &[Key], cost: &Cost) -> Result<bool> {
        if cost.new_items > 0 || cost.data > 0 {
            return Ok(false);
        }
        // (That shared nodes are copied is no reason to read any.)
        let cost = cost.unshared();
        if !self.store.may(Class::Freeing, &cost) {
            return Ok(false);
        }
        for k in keys {
            if self.store.path_is_shared(k)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `f` changes items in place, none of which gets longer. If there is no room
    /// for it as a change of `class`, it may use the last blocks: each copied node takes
    /// the place of one that becomes free (SPACE 5). `f` asks for that itself
    /// (`may_change_with_last`), because it knows what it changes.
    pub(super) fn in_place<T>(
        &mut self,
        class: Class,
        cost: Cost,
        last: Cost,
        mut f: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let r = self.txn(class, cost, &mut f);
        let full = matches!(r, Err(NxfsError::NoSpace))
            && !self.grouped
            && !self.changes_lost()
            && !self.store.has_room_with_chunk(class, &cost);
        match full {
            true => self.txn(Class::Freeing, last, f),
            false => r,
        }
    }

    /// `f` takes a name away. If the last blocks are needed for that, the mark of
    /// the deleted file goes into the one field that the subvolume has for it, and
    /// what stands there has to be finished first.
    /// The same for a file that gets shorter. `cost`: with an item as the mark.
    pub(super) fn removing<T>(
        &mut self,
        cost: Cost,
        mut f: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let r = self.txn(Class::Freeing, cost, &mut f);
        if !matches!(r, Err(NxfsError::NoSpace)) || self.grouped || self.changes_lost() {
            return r;
        }
        let ino = self.store.pending_ino(self.store.selected())?;
        let deleted = matches!(self.inode(ino), Ok(i) if i.nlink == 0);
        if ino == 0 || deleted && self.open.contains_key(&ino) {
            return r;
        }
        self.commit_batch()?;
        if !deleted {
            self.reclaim_tail(ino)?;
        } else if !self.reclaim_inode(ino, u64::MAX)? {
            return r;
        }
        self.txn(Class::Freeing, cost, f)
    }

    /// In `removing`, before anything is changed: whether there is room, and if an
    /// item can be the mark of `ino` (`true`) or only the field. `open`: nothing of
    /// it can be freed yet.
    pub(super) fn may_remove(
        &mut self,
        ino: u64,
        open: bool,
        keys: &[Key],
        cost: &Cost,
    ) -> Result<bool> {
        let class = self.store.class().min(Class::Giving);
        if self.store.may(class, cost) {
            return Ok(true);
        }
        let sv = self.store.selected();
        let taken = self.store.pending_ino(sv)?;
        if !open && (taken == 0 || taken == ino) && self.may_free(keys, &cost.without_mark())? {
            // (One that cannot be finished would hold the only field for good, and no
            // other file could be deleted.)
            if taken == 0 {
                self.can_be_freed(ino)?;
            }
            return Ok(false);
        }
        Err(NxfsError::NoSpace)
    }

    /// An error if an item of `ino` cannot be read.
    #[inline(never)]
    fn can_be_freed(&mut self, ino: u64) -> Result<()> {
        let end = ino.checked_add(1).ok_or(NxfsError::Corrupted)?;
        let (lo, hi) = (Key::new(ino, 0, 0), Key::new(end, 0, 0));
        self.store.range_visit(SV, lo, hi, usize::MAX, |k, v| {
            match k.ty {
                T_EXTENT_DATA => drop(FileExtent::decode(v)?),
                T_XATTR => drop(decode_xattrs(v)?),
                _ => {}
            }
            Ok(true)
        })
    }

    /// `may_remove` if nothing stays that needs a mark.
    pub(super) fn may_remove_all(&mut self, keys: &[Key], cost: &Cost) -> Result<bool> {
        match self.may_free(keys, &cost.without_mark())? {
            true => Ok(false),
            false => Err(NxfsError::NoSpace),
        }
    }

    /// The mark of a deleted inode, as `may_remove` has said.
    pub(super) fn mark_removed(&mut self, ino: u64, by_item: bool) -> Result<()> {
        let sv = self.store.selected();
        if by_item {
            return self.store.mark_set(sv, ino);
        }
        match self.store.mark_set_in_field(sv, ino)? {
            true => Ok(()),
            false => Err(NxfsError::NoSpace),
        }
    }

    /// Take the mapping `e` at key `k` away, but for its first `keep` blocks. If
    /// there is no room for all of it, and the transaction has changed nothing yet,
    /// a piece of it goes. `close` is what the transaction still does after it.
    ///
    /// The item goes first: in a tree shared with a snapshot this copies the leaf,
    /// which counts the snapshot's reference to the data before it is looked at.
    pub(super) fn free_from(
        &mut self,
        k: &Key,
        e: &FileExtent,
        keep: u64,
        close: &Cost,
    ) -> Result<Freed> {
        let gone = e.lblocks().checked_sub(keep).ok_or(NxfsError::Corrupted)?;
        let keys = [*k, inode_key(k.objectid)];
        let item = Cost::items(1, 0) + *close;
        if e.kind == EXT_LOST {
            if !self.may_free(&keys, &item)? {
                return Ok(Freed::Nothing);
            }
            self.keep_first(k, e, keep)?;
            return Ok(Freed::All(0));
        }
        let m = e.mapping().ok_or(NxfsError::Corrupted)?;
        let cuts = Cost::cut(u64::from(keep > 0));
        #[cfg(test)]
        let pieces = e.compression == 0 && in_pieces(self, &m)? && !self.store.path_is_shared(k)?;
        #[cfg(not(test))]
        let pieces = false;
        let most = item + cuts + Cost::freed(MAX_EXTENT_BLOCKS, 1);
        if pieces || !self.may_free(&keys, &most)? {
            // As much as this one needs.
            let (from, len, references) = self.store.mapped_extent(&m, self.store.key_owner())?;
            // (A snapshot that shares the leaf is counted once the leaf is copied.)
            let shared = self.store.path_is_shared(k)?;
            let references = references + u64::from(shared);
            let cost = match (references, e.compression) {
                (2.., _) => Cost { extents: 1, ..item },
                (_, 0) => item + cuts + Cost::freed(len - keep.min(len), 1),
                _ if keep > 0 => item,
                _ => item + Cost::freed(len, 1),
            };
            if pieces || !self.may_free(&keys, &cost)? {
                let whole = references > 1
                    || e.compression != 0
                    || self.store.class() != Class::Freeing
                    || self.store.has_changes();
                return match whole {
                    true => Ok(Freed::Nothing),
                    false => self.free_piece(k, e, keep, (from, from + len), &item),
                };
            }
        }
        self.keep_first(k, e, keep)?;
        if e.compression != 0 && keep > 0 {
            // (Its blocks can be read only together: they stay.)
            let key_owner = self.store.key_owner();
            self.store.add_data_ref(&m, key_owner, 0)?;
        } else {
            self.unmap_data(&m, m.start + keep, m.len - keep, i64::from(keep > 0))?;
        }
        Ok(Freed::All(gone))
    }

    /// Of item `e` at `k` only the first `keep` blocks stay.
    fn keep_first(&mut self, k: &Key, e: &FileExtent, keep: u64) -> Result<()> {
        if keep > 0 {
            self.store.insert(SV, *k, &e.part(0, keep)?.encode())
        } else {
            self.store.delete_existing(SV, k)
        }
    }

    /// Free at most 256 blocks of extent `of`, which only the mapping `e` refers to:
    /// first what no mapping covers, then from its end (SPACE 5).
    fn free_piece(
        &mut self,
        k: &Key,
        e: &FileExtent,
        keep: u64,
        of: (u64, u64),
        close: &Cost,
    ) -> Result<Freed> {
        let m = e.mapping().ok_or(NxfsError::Corrupted)?;
        let (from, to) = of;
        let keys = [*k, inode_key(k.objectid)];
        let (a, z, before) = self.store.pieces_of(of, (m.start, m.end()?));
        let cut = Cost {
            extents: 1,
            new_extents: 1,
            ..Cost::freed(256, 1)
        };
        if !self.may_free(&keys, &(*close + cut))? {
            return Ok(Freed::Nothing);
        }
        #[cfg(test)]
        TEST_PIECES.with(|n| n.set(n.get() + 1));
        if to > z {
            let at = before(to).max(z);
            self.release_data(at, to - at, of)?;
            return Ok(Freed::Part(0));
        }
        if from < a {
            // (As many as from the end: it does not matter where they end.)
            let piece = to.saturating_sub(before(to)).max(1);
            let end = (from + piece).min(a);
            self.release_data(from, end - from, of)?;
            return Ok(Freed::Part(0));
        }
        let stays = before(z).max(m.start + keep) - m.start;
        if stays == 0 || stays >= m.len {
            return Ok(Freed::Nothing); // (There was no room for that.)
        }
        self.store.insert(SV, *k, &e.part(0, stays)?.encode())?;
        self.release_data(m.start + stays, to - m.start - stays, of)?;
        Ok(match stays == keep {
            true => Freed::All(m.len - stays),
            false => Freed::Part(m.len - stays),
        })
    }
}
