// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! `Volume::grow`.

use super::*;

impl<D: BlockDevice> Volume<D> {
    /// The size of a volume on a single device in blocks, all of them counted: what `grow`
    /// takes. The device can be larger.
    pub fn total_blocks(&self) -> u64 {
        self.store.committed.total_blocks
    }

    /// Make a volume on a single device `blocks` blocks large, at least 17 more than now
    /// (a volume never gets smaller). If the device has fewer blocks, it is asked to
    /// become larger (`BlockDevice::resize`), as an image file can. Files can be open.
    ///
    /// All of it or nothing, also after a crash; the next mount that may write does what
    /// is missing then. `Invalid`: not with this size or on this device, or the volume has
    /// grown 32 times. `NotSupported`: a pool; it gets more members. `Corrupted`: a repair
    /// comes first. With the present size it does nothing.
    pub fn grow(&mut self, blocks: u64) -> Result<()> {
        if self.store.is_read_only() {
            return Err(NxfsError::ReadOnly);
        }
        self.commit_batch()?;
        self.store.enlarge(blocks, self.now)
    }
}
