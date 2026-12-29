// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Features that nothing uses any more (COMPATIBILITY 3).

use super::*;
use crate::format::records::set_feature_use;
use crate::format::registry::{ENCRYPTION_FEATURE, Feature, LZ4_FEATURE, RECORD_FEATURES};

/// The features that can be turned off again. (A pool stays one.)
const DROPPABLE: [Feature; 2] = [LZ4_FEATURE, ENCRYPTION_FEATURE];

impl<D: BlockDevice> Volume<D> {
    /// Count again what needs each feature, and turn off those that nothing needs,
    /// so that a version without them can open the volume. The names of these. The
    /// first use turns a feature on again.
    ///
    /// The counting is a whole check. `Corrupted`: it found a problem, so something
    /// can be there that nobody counted.
    #[inline(never)]
    pub fn drop_unused_features(&mut self) -> Result<Vec<&'static str>> {
        self.sync()?;
        if self.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        let report = self.check();
        if report.no_memory {
            return Err(NxfsError::NoMem);
        }
        if !report.ok() {
            return Err(NxfsError::Corrupted);
        }
        // (The check has compared them with what is there.)
        let slot = &self.store.committed;
        let uses = |f: &Feature| match f.bit {
            bit if bit == LZ4_FEATURE.bit => slot.counts.lz4,
            _ => slot.counts.encrypted,
        };
        let unused = |f: &Feature| slot.incompat.has(f.bit) && uses(f) == 0;
        let unused: Vec<Feature> = DROPPABLE.into_iter().filter(unused).collect();
        if unused.is_empty() {
            return Ok(Vec::new());
        }
        self.store.commit_records(self.now, |slot, records| {
            for f in &unused {
                slot.incompat.remove(f.bit);
                if let Some(old) = records.get(RECORD_FEATURES) {
                    let new = set_feature_use(&old.data, f.class as u8, f.bit, None)?;
                    records.set(RECORD_FEATURES, new);
                }
            }
            Ok(())
        })?;
        if unused.iter().any(|f| f.bit == LZ4_FEATURE.bit) {
            self.compress = false;
        }
        Ok(unused.iter().map(|f| f.name).collect())
    }
}
