// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// Give a subvolume that repair changed a new uuid, and take away what it
    /// was received as, if an incremental stream could start from it: the other
    /// side has the old content, and what was lost here would silently be missing
    /// in every later copy. `false`: no stream can.
    pub(super) fn renew_identity(&mut self, id: u64) -> Result<bool> {
        let flags = self.subvol_item(id)?.flags;
        if flags & SUBVOL_DELETING != 0 {
            return Ok(false);
        }
        let had = self.store.delete(ROOT_TREE, &Key::new(id, T_RECEIVED, 0))?;
        if !had && flags & SUBVOL_READ_ONLY == 0 {
            return Ok(false);
        }
        let uuid = self.new_subvol_uuid(id);
        self.edit_subvol(id, |sv| sv.uuid = uuid)?;
        Ok(true)
    }

    /// The subvolumes that `renew_identity` is for.
    pub(super) fn frozen_subvols(&mut self) -> Result<BTreeSet<u64>> {
        let mut out = BTreeSet::new();
        for (id, flags) in self.subvol_entries()? {
            let received = Key::new(id, T_RECEIVED, 0);
            if flags & SUBVOL_READ_ONLY != 0 || self.store.get(ROOT_TREE, &received)?.is_some() {
                out.insert(id);
            }
        }
        Ok(out)
    }

    pub(super) fn say_renewed(&mut self, id: u64, log: &mut RepairLog) {
        let name = self.subvol_item(id).map(|sv| sv.name).unwrap_or_default();
        let line = format!(
            "snapshot {:?} (subvolume {id}) is not what it was: it got a new identity, and no incremental send or receive can start from it any more. Send the next snapshot in full",
            String::from_utf8_lossy(&name)
        );
        if !log.actions.contains(&line) {
            log.actions.push(line);
        }
    }
}
