// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

impl<D: BlockDevice> Volume<D> {
    pub(crate) fn csum_insert(&mut self, start: u64, crcs: &[u32]) -> Result<()> {
        self.store.csum_insert(start, crcs)
    }

    pub(crate) fn csum_get(&self, block: u64) -> Result<Option<u32>> {
        self.store.csum_get(block)
    }
}
