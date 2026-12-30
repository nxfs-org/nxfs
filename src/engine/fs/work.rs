// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Whether reclamation work is pending: orphans (unlinked while open,
    /// or left by a crash), truncate tails, subvolume drops, or leftover
    /// `SUBVOL_RECEIVING` subvolumes from an interrupted receive.
    /// Locked encrypted roots' orphans and truncate tails are skipped until
    /// unlocked (drops still run locked), and so is what this mount passed over
    /// because of damage (`damaged_pending`): nothing here can finish it.
    pub fn reclaim_pending(&mut self) -> Result<bool> {
        for (id, flags) in self.sound_subvols()? {
            if self.work_in(id, flags)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether something of what was deleted before now can be freed. `now` is
    /// `next_file_number` of then: later files have higher numbers, so programs that
    /// go on deleting new files do not keep a caller waiting for ever. A deleted file that is
    /// still open does not count either.
    pub fn reclaim_pending_before(&mut self, now: u64) -> Result<bool> {
        for (id, flags) in self.sound_subvols()? {
            if id != self.store.selected() && self.work_in(id, flags)? {
                return Ok(true);
            }
        }
        match self.next_work(0, true) {
            Ok(ino) => Ok(ino.is_some_and(|ino| ino < now)),
            Err(e) if self.cannot_be_read(e) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// The number that the next new file in the selected subvolume gets. (An encrypted one
    /// keeps it elsewhere, and says nothing useful here.)
    pub fn next_file_number(&self) -> Result<u64> {
        Ok(self.subvol_item_shared(self.store.selected())?.next_ino)
    }

    /// Whether there is work in subvolume `id`, or it is to go.
    fn work_in(&mut self, id: u64, flags: u32) -> Result<bool> {
        if flags & SUBVOL_DELETING != 0 {
            return Ok(!self.stuck.contains(&subvol::drop_key(id)));
        }
        if flags & SUBVOL_RECEIVING != 0 {
            return Ok(true);
        }
        // The flag of an encrypted one is not protected: look there.
        let may_have = match flags & SUBVOL_F_ENCRYPTED {
            0 => flags & SUBVOL_WORK != 0,
            _ => self.store.is_root_unlocked(id),
        };
        if !may_have || self.is_subvol_pinned(id) || self.stuck.contains(&reclaim::work_key(id, 0))
        {
            return Ok(false);
        }
        let mut from = Some(0);
        while let Some(ino) = from {
            match self.store.next_mark(id, ino) {
                Ok(Some(ino)) if self.stuck.contains(&reclaim::work_key(id, ino)) => {
                    from = ino.checked_add(1);
                }
                Ok(None) => break,
                // (The work finds out about what cannot be read.)
                Ok(Some(_)) => return Ok(true),
                Err(e) if self.cannot_be_read(e) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// How many deleted files, truncate tails and deleted subvolumes
    /// reclamation has passed over in this mount because they are damaged. They
    /// keep their space; `fsck` shows the damage and `repair` treats it.
    pub fn damaged_pending(&self) -> usize {
        self.stuck.len()
    }

    /// Mount-time reclamation is best effort. Pending orphans,
    /// tails, subvolume drops and leftover incomplete receives are durable
    /// and resumable. If the device refuses a write (for example a
    /// quota-limited overlay that the allocator cannot see), they stay
    /// pending, the refusal is counted in `deferred_reclaim_errors`, and
    /// the mount completes, so the user can free space. A refusal before
    /// the commit point aborts that batch cleanly, and the volume stays
    /// read-write; a refusal at the slot write leaves the store needing a
    /// remount, so the volume is mounted read-only instead of failing.
    #[inline(never)]
    pub(crate) fn mount_reclaim(&mut self) {
        if self.store.is_read_only() {
            return;
        }
        if self.reclaim(u64::MAX).is_err() {
            self.deferred_reclaim_errors += 1;
            if self.store.needs_remount() {
                self.store
                    .force_read_only(super::super::store::WhyReadOnly::WriteRefused);
            }
        }
    }
}
