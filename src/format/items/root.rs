// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Items of the root tree but for subvolumes and keys (FORMAT 7.1).

use super::{Volume, is_subvol, number};
use crate::format::fields::layout;
use crate::format::ptr::Ptr40;
use crate::format::{Result, must};

layout! {
    /// `(tree, ROOT, 0)`. A pointer to block 0 means "no tree".
    RootItemRef, RootItemMut, ROOT_ITEM_FIELDS, len 48;
    0 tree set_tree: Ptr40;
    40 flags set_flags: u32;
}

impl<'a> RootItemRef<'a> {
    pub fn parse(vol: &Volume, b: &'a [u8]) -> Result<Self> {
        let r = Self::over(b)?;
        if !r.tree().0.is_none() {
            vol.check_ptr(&r.tree().0)?;
        }
        Ok(r)
    }
}

/// `(0, DEFAULT_SUBVOL, 0)`.
pub fn default_subvol(b: &[u8]) -> Result<u64> {
    let n = number(b)?;
    must(is_subvol(n), "default subvolume: number")?;
    Ok(n)
}

layout! {
    /// `(subvol, RECEIVED, 0)`.
    ReceivedRef, ReceivedMut, RECEIVED_FIELDS, len 24;
    0 sender_uuid set_sender_uuid: [u8; 16];
    16 sender_birth set_sender_birth: u64;
}

layout! {
    /// `(subvol, SALVAGE, 0)`.
    SalvageRef, SalvageMut, SALVAGE_FIELDS, len 88;
    0 new_tree set_new_tree: Ptr40;
    40 old_tree set_old_tree: Ptr40;
    80 copied set_copied: u64;
}

impl<'a> SalvageRef<'a> {
    /// The old tree is only compared, never followed (REPAIR 4).
    pub fn parse(vol: &Volume, b: &'a [u8]) -> Result<Self> {
        let s = Self::over(b)?;
        vol.check_ptr(&s.new_tree().0)?;
        Ok(s)
    }
}
