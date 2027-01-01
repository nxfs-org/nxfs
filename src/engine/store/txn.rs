// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Store<D> {
    pub fn begin(&mut self) -> Result<()> {
        if self.read_only {
            return Err(NxfsError::ReadOnly);
        }
        if self.needs_remount {
            return Err(NxfsError::Io);
        }
        if self.txn.is_some() {
            return Err(NxfsError::Invalid);
        }
        // What an earlier call could not read says nothing about this one.
        self.nc.get_mut().unread = None;
        self.load_groups()?;
        self.use_leaving(false);
        self.refresh_blocked();
        self.join_old = true;
        let tgen = self.generation_after(self.committed.generation)?;
        self.txn = Some(try_box(Txn {
            tgen,
            roots: Default::default(),
            loaded_roots: Default::default(),
            dirty: Default::default(),
            work: false,
            pending_alloc: Vec::new(),
            pending_alloc_index: PendingAllocIndex::default(),
            pending_free: Vec::new(),
            cuts: 0,
            allocated: Default::default(),
            pinned: Default::default(),
            used: self.committed.total_used_blocks,
            poisoned: false,
            ref_delta: Default::default(),
            folded: Vec::new(),
            zone_mode: MODE_META,
            kind_used: self.kind_used,
            kind_pinned: [0; 5],
            counts: self.committed.counts,
            next_subvol: self.committed.next_subvol_id,
            meta_cursor: self.meta_cursor,
            data_cursor: self.data_cursor,
            new_chunks: Vec::new(),
            known: Default::default(),
            undo: None,
        })?);
        // Readers take `&self` and do not record roots in the transaction:
        // record the current subvolume's root once here, as its first read
        // used to (a lookup failure surfaces at that first read instead).
        let _ = self.root_of(CUR_SUBVOL);
        Ok(())
    }

    /// Drop the running transaction: the committed state is untouched.
    pub fn abort(&mut self) {
        debug_assert!(
            self.txn.as_ref().is_none_or(|txn| txn.undo.is_none()),
            "abort with active savepoint journal"
        );
        if let Some(t) = self.txn.take() {
            self.drop_new_chunks(&t.new_chunks, &[]);
        }
        self.use_leaving(false);
        self.nc.get_mut().free_room();
        self.forget_full();
        self.restore_held();
        if self.is_pool() {
            self.refresh_blocked();
            self.count_kinds();
        }
        #[cfg(test)]
        self.test_kinds_agree();
        // Rows written in the transaction are free again: their buffered
        // parity must never reach the disk.
        self.dev.txn_discard();
    }

    pub fn txn_gen(&self) -> u64 {
        self.txn
            .as_ref()
            .map_or(self.committed.generation, |t| t.tgen)
    }

    /// (On the heap and out of line, as what belongs to it: it is not to count as stack of
    /// the calls that the tests measure.)
    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn test_txn_snapshot(&self) -> Option<Box<TxnSnapshot>> {
        if !TEST_ORACLE_ENABLED.with(core::cell::Cell::get) {
            return None;
        }
        self.txn.clone().map(|mut txn| {
            txn.undo = None;
            Box::new(TxnSnapshot {
                txn,
                chunks: self.all_chunks(),
                zones: ZoneSnapshot {
                    excl: [
                        self.zones.excl[0].0.clone(),
                        self.zones.excl[1].0.clone(),
                        self.zones.excl[2].0.clone(),
                    ],
                    kinds: self.zones.kinds.clone(),
                    raidz: self.zones.raidz.clone(),
                    caps: self.zones.caps,
                    typed: self.zones.typed,
                },
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn test_assert_undo_released(&self, context: &str) {
        if TEST_ORACLE_ENABLED.with(core::cell::Cell::get) {
            assert!(
                self.txn.as_ref().is_some_and(|txn| txn.undo.is_none()),
                "{context}: Txn.undo not released"
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn test_last_undo_entries() -> usize {
        TEST_LAST_UNDO_ENTRIES.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn test_record_txn_changes(
        &self,
        expected: &Option<Box<TxnSnapshot>>,
        context: &str,
    ) {
        let Some(expected) = expected else {
            return;
        };
        let Some(actual) = self.txn.as_ref() else {
            panic!("{context}: transaction disappeared before rollback");
        };
        let changed = actual.test_changed_fields(&expected.txn);
        if !changed.is_empty() {
            TEST_CHANGED_ROLLBACKS.with(|count| count.set(count.get() + 1));
        }
        if actual.poisoned {
            TEST_POISONED_ROLLBACKS.with(|count| count.set(count.get() + 1));
        }
        TEST_CHANGED_FIELDS.with(|counts| {
            let mut counts = counts.borrow_mut();
            for field in changed {
                *counts.entry(field).or_insert(0) += 1;
            }
        });
    }

    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn test_assert_txn_restored(
        &self,
        expected: &Option<Box<TxnSnapshot>>,
        context: &str,
    ) {
        match (self.txn.as_ref(), expected) {
            (Some(actual), Some(expected)) => {
                actual.assert_test_eq(&expected.txn, context);
                assert_eq!(
                    self.all_chunks(),
                    expected.chunks,
                    "{context}: dynamic chunk list"
                );
                let zones = ZoneSnapshot {
                    excl: [
                        self.zones.excl[0].0.clone(),
                        self.zones.excl[1].0.clone(),
                        self.zones.excl[2].0.clone(),
                    ],
                    kinds: self.zones.kinds.clone(),
                    raidz: self.zones.raidz.clone(),
                    caps: self.zones.caps,
                    typed: self.zones.typed,
                };
                assert_eq!(zones, expected.zones, "{context}: allocation zones");
            }
            (_, None) => return,
            (actual, expected) => panic!(
                "{context}: transaction presence differs: actual {}, expected {}",
                actual.is_some(),
                expected.is_some()
            ),
        }
        TEST_ROLLBACK_ASSERTIONS.with(|count| count.set(count.get() + 1));
    }

    #[cfg(test)]
    pub(crate) fn test_rollback_assertions() -> usize {
        TEST_ROLLBACK_ASSERTIONS.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    pub(crate) fn test_enable_txn_oracle(enabled: bool) {
        TEST_ORACLE_ENABLED.with(|value| value.set(enabled));
    }

    #[cfg(test)]
    pub(crate) fn test_reset_txn_oracle_stats() {
        TEST_ROLLBACK_ASSERTIONS.with(|count| count.set(0));
        TEST_POISONED_ROLLBACKS.with(|count| count.set(0));
        TEST_CHANGED_ROLLBACKS.with(|count| count.set(0));
        TEST_CHANGED_FIELDS.with(|counts| counts.borrow_mut().clear());
    }

    #[cfg(test)]
    pub(crate) fn test_changed_rollbacks_total() -> usize {
        TEST_CHANGED_ROLLBACKS.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    pub(crate) fn test_changed_rollbacks(field: &str) -> usize {
        TEST_CHANGED_FIELDS.with(|counts| *counts.borrow().get(field).unwrap_or(&0))
    }

    #[cfg(test)]
    pub(crate) fn test_poisoned_rollbacks() -> usize {
        TEST_POISONED_ROLLBACKS.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    pub(crate) fn test_new_chunks_len(&self) -> usize {
        self.txn.as_ref().map_or(0, |txn| txn.new_chunks.len())
    }

    /// `Invalid` if a changing call failed in the running transaction and was
    /// not rolled back: its changes may be half done.
    pub(crate) fn not_poisoned(&self) -> Result<()> {
        match &self.txn {
            Some(t) if t.poisoned => Err(NxfsError::Invalid),
            _ => Ok(()),
        }
    }

    /// Record a failed mutating call: the transaction can only be aborted.
    pub(super) fn poison_on<T>(&mut self, r: Result<T>) -> Result<T> {
        if r.is_err()
            && let Some(t) = self.txn.as_mut()
        {
            t.poisoned = true;
        }
        r
    }

    /// End of a free or allocated run `[start, start+len)`, validated to lie
    /// inside the allocatable region (decoded values: corruption otherwise).
    pub fn run_end(&self, start: u64, len: u64) -> Result<u64> {
        let end = start.checked_add(len).ok_or(NxfsError::Corrupted)?;
        if len == 0 || start < FIRST_DATA_BLOCK || end > self.data_end() {
            return Err(NxfsError::Corrupted);
        }
        Ok(end)
    }

    /// Blocks allocated (committed view + this transaction).
    pub fn used_blocks(&self) -> u64 {
        self.txn
            .as_ref()
            .map_or(self.committed.total_used_blocks, |t| t.used)
    }
}
