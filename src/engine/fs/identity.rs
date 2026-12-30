// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What a volume is called: its name (FORMAT 3.2, record 2) and the UUID that
//! users and other programs see (FORMAT 3.4). Each change is one commit that
//! touches the slot only.

use alloc::string::String;

use super::*;
use crate::format::records_volume::{new_volume_name, volume_name};
use crate::format::registry::RECORD_NAME;

impl<D: BlockDevice> Volume<D> {
    /// The name of the volume, or "" if it has none. (Nothing depends on it: a
    /// damaged one is none.)
    pub fn volume_name(&self) -> String {
        let name = self.store.record(RECORD_NAME).unwrap_or_default();
        volume_name(&name).map(String::from).unwrap_or_default()
    }

    /// Name the volume; "" takes the name away. `NameTooLong`: more than 128 bytes.
    pub fn set_volume_name(&mut self, name: &str) -> Result<()> {
        let data = new_volume_name(name).ok_or(NxfsError::NameTooLong)?;
        self.sync()?;
        self.store.commit_records(self.now, |_, records| {
            records.set(RECORD_NAME, data);
            Ok(())
        })
    }

    /// The UUID by which users and other programs know the volume. Copies of an
    /// image have the same until one gets its own (`new_public_uuid`).
    pub fn public_uuid(&self) -> [u8; 16] {
        self.store.committed.public_uuid
    }

    /// Give this copy of a volume a UUID of its own. File handles from before,
    /// which have the old one in them, are stale then. `NoRandom`: there are no
    /// random numbers.
    pub fn new_public_uuid(&mut self) -> Result<[u8; 16]> {
        let mut uuid = [0; 16];
        self.random_bytes(&mut uuid)?;
        // (A random one, as RFC 9562 marks it. So it is never zero.)
        uuid[6] = uuid[6] & 0x0f | 0x40;
        uuid[8] = uuid[8] & 0x3f | 0x80;
        self.sync()?;
        self.store.commit_records(self.now, |slot, _| {
            slot.public_uuid = uuid;
            Ok(())
        })?;
        Ok(uuid)
    }
}
