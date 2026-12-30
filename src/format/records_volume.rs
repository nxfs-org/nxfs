// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// What stands in record 2 and record 3 of the commit slot (FORMAT 3.2 and
// 3.3): the name of the volume, and its sizes from before it has grown.

use super::{FormatError, MAX_TOTAL_BLOCKS, MIN_TOTAL_BLOCKS, Result, TAIL_BLOCKS, get_u64, must};
use alloc::vec::Vec;

/// Longest name of a volume, in bytes.
pub const MAX_VOLUME_NAME: usize = 128;
/// Record 3 has at most so many sizes; then the volume cannot grow any more.
pub const MAX_OLD_SIZES: usize = 32;

/// The name in record 2. Nothing depends on it: whoever finds it damaged goes
/// on without a name.
pub fn volume_name(data: &[u8]) -> Result<&str> {
    must(data.len() <= MAX_VOLUME_NAME, "volume name: too long")?;
    core::str::from_utf8(data).map_err(|_| FormatError::Damaged("volume name: not UTF-8"))
}

/// Record 2 for a name. `None`: it is too long. (No name: no data, and
/// `Records::set` then takes the record away.)
pub fn new_volume_name(name: &str) -> Option<Vec<u8>> {
    (name.len() <= MAX_VOLUME_NAME).then(|| name.as_bytes().to_vec())
}

/// Record 3: each `total_blocks` from before.
#[derive(Clone, Copy, Debug)]
pub struct OldSizes<'a>(&'a [u8]);

impl<'a> OldSizes<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        must(data.len().is_multiple_of(8), "old sizes: length")?;
        must(
            (1..=MAX_OLD_SIZES).contains(&(data.len() / 8)),
            "old sizes: how many",
        )?;
        let s = OldSizes(data);
        must(
            s.iter()
                .all(|n| (MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&n)),
            "old sizes: no size of a volume",
        )?;
        must(s.iter().is_sorted_by(|a, b| a < b), "old sizes: order")?;
        Ok(s)
    }

    /// All of them, ascending, also those that name no old end.
    pub fn iter(&self) -> impl Iterator<Item = u64> + use<'a> {
        self.0.as_chunks::<8>().0.iter().map(|b| get_u64(b, 0))
    }

    /// Those that name an old end of a volume that has `total` blocks now: the
    /// 17 blocks before each are never used. A larger one is no damage, but
    /// nothing is read or written there.
    pub fn ends(&self, total: u64) -> impl Iterator<Item = u64> + use<'a> {
        let last = total.checked_sub(TAIL_BLOCKS);
        self.iter().filter(move |&n| last.is_some_and(|l| n <= l))
    }
}
