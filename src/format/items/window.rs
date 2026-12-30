// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Checksums and tags (FORMAT 7.4): one item for each window of blocks, with a
// mask that says for which of them there is a value.

use crate::format::{Key, Result, must};
use alloc::vec::Vec;

/// `MASK` bytes of mask, so 8 times as many blocks, and `N` bytes for each
/// block whose bit is set.
#[derive(Clone, Copy, Debug)]
pub struct Window<'a, const MASK: usize, const N: usize> {
    first: u64,
    b: &'a [u8],
}

/// `(first block, CSUM, 0)`: CRC32C of each written block.
pub type Checksums<'a> = Window<'a, 32, 4>;
/// `(first block, CRYPT_TAG, 0)`: tag of each written block.
pub type Tags<'a> = Window<'a, 8, 16>;

impl<'a, const MASK: usize, const N: usize> Window<'a, MASK, N> {
    pub const BLOCKS: u64 = 8 * MASK as u64;
    pub const MAX_LEN: usize = MASK + 8 * MASK * N;

    /// First block of the window in which `block` lies.
    pub const fn start(block: u64) -> u64 {
        block - block % Self::BLOCKS
    }

    /// An item that fails here holds nothing. It stops neither a write to its
    /// window nor the freeing of blocks there.
    pub fn parse(key: Key, b: &'a [u8]) -> Result<Self> {
        must(
            key.objectid.is_multiple_of(Self::BLOCKS) && key.offset == 0,
            "window: key",
        )?;
        must(b.len() > MASK, "window: too short")?;
        let set: usize = b[..MASK].iter().map(|m| m.count_ones() as usize).sum();
        must(set > 0 && b.len() == MASK + N * set, "window: length")?;
        Ok(Window {
            first: key.objectid,
            b,
        })
    }

    pub fn mask(&self) -> [u8; MASK] {
        core::array::from_fn(|i| self.b[i])
    }

    /// Number of blocks before `block` that have a value.
    fn rank(&self, block: u64) -> usize {
        let bit = block.saturating_sub(self.first).min(Self::BLOCKS) as usize;
        let whole: u32 = self.b[..bit / 8].iter().map(|m| m.count_ones()).sum();
        let part = match bit % 8 {
            0 => 0,
            n => (self.b[bit / 8] & ((1 << n) - 1)).count_ones(),
        };
        (whole + part) as usize
    }

    /// The values of the blocks `[from, to)` that have one, in order.
    pub fn values(&self, from: u64, to: u64) -> &'a [u8] {
        let (a, z) = (self.rank(from), self.rank(to.max(from)));
        &self.b[MASK + a * N..MASK + z * N]
    }

    pub fn get(&self, block: u64) -> Option<[u8; N]> {
        let value = self.values(block, block.checked_add(1)?);
        value.try_into().ok()
    }

    /// Every block that has a value, in order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, [u8; N])> + use<'a, MASK, N> {
        let w = *self;
        (0..Self::BLOCKS).filter_map(move |i| {
            let block = w.first.checked_add(i)?;
            Some((block, w.get(block)?))
        })
    }

    /// The item for the window that begins at `first`. `None`: no block has a
    /// value, so there is no item.
    pub fn build(first: u64, value: impl Fn(u64) -> Option<[u8; N]>) -> Option<Vec<u8>> {
        let mut v = alloc::vec![0; MASK];
        for i in 0..8 * MASK {
            if let Some(value) = value(first + i as u64) {
                v[i / 8] |= 1 << (i % 8);
                v.extend_from_slice(&value);
            }
        }
        (v.len() > MASK).then_some(v)
    }
}
