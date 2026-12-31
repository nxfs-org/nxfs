// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    /// Snapshot of the running transaction (per-call rollback in batched
    /// mode).
    pub fn savepoint(&mut self) -> Option<SavePoint> {
        let t = self.txn.as_mut()?;
        debug_assert!(t.undo.is_none(), "nested savepoint");
        t.undo = Some(txn_undo::Undo::start(t));
        Some(SavePoint(self.dev.txn_mark(), self.nc.get_mut().out))
    }

    #[cfg(test)]
    pub(crate) fn test_node_cache(&mut self) -> &mut NodeCache {
        self.nc.get_mut()
    }

    #[cfg(test)]
    pub(crate) fn test_full_savepoint(&self) -> Option<TestFullSavePoint> {
        self.txn.as_ref().map(|txn| {
            debug_assert!(txn.undo.is_none());
            TestFullSavePoint((**txn).clone(), self.dev.txn_mark())
        })
    }

    #[cfg(test)]
    pub(crate) fn test_full_rollback(&mut self, sp: TestFullSavePoint) {
        debug_assert!(
            self.txn.as_ref().is_none_or(|txn| txn.undo.is_none()),
            "full test rollback with active journal"
        );
        let made = self
            .txn
            .take()
            .map(|txn| txn.new_chunks)
            .unwrap_or_default();
        self.drop_new_chunks(&made, &sp.0.new_chunks);
        self.txn = Some(Box::new(sp.0));
        self.dev.txn_rollback_to(sp.1);
        self.forget_full();
        self.rebuild_zones();
    }

    /// Finish a successful call and release its undo journal before any
    /// operation that may commit the running transaction.
    pub fn release_savepoint(&mut self) {
        let undo = self
            .txn
            .as_mut()
            .and_then(|t| t.undo.take())
            .expect("active savepoint");
        #[cfg(test)]
        TEST_LAST_UNDO_ENTRIES.with(|count| count.set(undo.entry_count()));
        drop(undo);
    }

    /// Return the running transaction to a savepoint: every change made
    /// after it is discarded (blocks it allocated become free again; data
    /// written to them is unreferenced).
    pub fn rollback(&mut self, sp: SavePoint) {
        let t = self
            .txn
            .as_mut()
            .expect("savepoint without running transaction");
        let undo = t.undo.take().expect("active savepoint");
        let gave_back = undo.took_blocks();
        let (dropped, intact) = undo.rollback(t);
        if !intact {
            // Never commit a half-undone call. The next call of the batch
            // clears the poison flag, but not this one.
            debug_assert!(false, "undo event without its leaf");
            self.needs_remount = true;
        }
        self.drop_new_chunks(&dropped, &[]);
        self.dev.txn_rollback_to(sp.0);
        self.nc.get_mut().out = sp.1; // its new versions do not come
        // A call that failed before it allocated anything gives nothing back.
        if gave_back || !dropped.is_empty() {
            self.forget_full();
            self.rebuild_zones();
        }
        if self.is_pool() {
            // (Another set of chunks can count now: `use_leaving`.)
            self.count_kinds();
        }
    }

    /// Unmap the chunks in `made` that are not in `keep` (their
    /// transaction, or the calls after a savepoint, did not commit), then
    /// rebuild the zones without them.
    pub(super) fn drop_new_chunks(&mut self, made: &[ChunkItem], keep: &[ChunkItem]) {
        let mut any = false;
        for c in made {
            if !keep.contains(c) {
                self.unmap_chunk(c.logical);
                if let Some(groups) = self.groups.as_mut() {
                    let gone = groups.remove(&c.logical);
                    gone.map(|g| self.bitmap_places.remove(&g.bitmaps(1).0));
                }
                any = true;
            }
        }
        if any {
            self.rebuild_zones();
        }
    }
}
