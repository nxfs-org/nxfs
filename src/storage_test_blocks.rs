// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Blocks of a `MemoryDisk` in the library's tests.
//!
//! Crash sweeps and random histories copy whole devices many times and then
//! change a few blocks: copying was most of their time (38 of 45 stack
//! samples of random pool histories, when it was measured). Copies share
//! pieces of `PIECE` blocks until one of them is written.

use super::BLOCK_SIZE;
use alloc::sync::Arc;
use alloc::vec::Vec;

const PIECE: usize = 16;
type Piece = [[u8; BLOCK_SIZE]; PIECE];

#[derive(Clone, Debug)]
pub(super) struct TestBlocks {
    pieces: Vec<Arc<Piece>>,
    len: usize,
}

/// Zeros straight from the allocator, so that a large device costs only what
/// is written to it.
fn blank() -> Arc<Piece> {
    // SAFETY: all bytes zero is a valid array of bytes.
    unsafe { Arc::<Piece>::new_zeroed().assume_init() }
}

impl TestBlocks {
    pub fn new(len: usize) -> Self {
        let pieces = (0..len.div_ceil(PIECE)).map(|_| blank()).collect();
        Self { pieces, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn get(&self, i: usize) -> Option<&[u8; BLOCK_SIZE]> {
        (i < self.len).then(|| &self.pieces[i / PIECE][i % PIECE])
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut [u8; BLOCK_SIZE]> {
        if i >= self.len {
            return None;
        }
        let piece = &mut self.pieces[i / PIECE];
        if Arc::get_mut(piece).is_none() {
            // `Arc::make_mut` would build the copy on the stack. Heap
            // measurements do not count it: a real device has no such copy.
            let mut own = crate::engine::windows_tests::uncounted(blank);
            Arc::get_mut(&mut own).unwrap().copy_from_slice(&piece[..]);
            *piece = own;
        }
        Some(&mut Arc::get_mut(piece).unwrap()[i % PIECE])
    }

    pub fn zero(&mut self, range: core::ops::Range<usize>) {
        for i in range {
            // Reading first keeps blank and shared pieces as they are.
            if self.get(i).unwrap().iter().any(|&x| x != 0) {
                self.get_mut(i).unwrap().fill(0);
            }
        }
    }

    /// Only grows, like a `MemoryDisk`, and with zeros (`_fill`).
    pub fn resize(&mut self, len: usize, _fill: [u8; BLOCK_SIZE]) {
        self.pieces.resize_with(len.div_ceil(PIECE), blank);
        self.len = len;
    }
}

#[test]
fn copies_of_a_memory_disk_are_independent() {
    use super::{BlockDevice, MemoryDisk};
    let n = 3 * PIECE as u64 + 5;
    let mut a = MemoryDisk::new(n as usize);
    for i in 0..n {
        a.write_block(i, &[i as u8 + 1; BLOCK_SIZE]).unwrap();
    }
    let read = |d: &MemoryDisk, i| {
        let mut b = [0; BLOCK_SIZE];
        d.read_block(i, &mut b).map(|()| b)
    };
    let mut b = a.clone();
    b.write_block(20, &[200; BLOCK_SIZE]).unwrap();
    a.write_block(21, &[210; BLOCK_SIZE]).unwrap();
    b.discard(PIECE as u64, 2).unwrap();
    b.resize(n + PIECE as u64).unwrap();
    for i in 0..n {
        let old = [i as u8 + 1; BLOCK_SIZE];
        let (x, y) = match i {
            20 => (old, [200; BLOCK_SIZE]),
            21 => ([210; BLOCK_SIZE], old),
            16 | 17 => (old, [0; BLOCK_SIZE]),
            _ => (old, old),
        };
        assert!(
            read(&a, i) == Ok(x) && read(&b, i) == Ok(y),
            "block {i} is not right"
        );
    }
    assert!(read(&a, n).is_err() && a.write_block(n, &[0; BLOCK_SIZE]).is_err());
    assert!(read(&b, n) == Ok([0; BLOCK_SIZE]) && read(&b, n + PIECE as u64).is_err());
    assert_eq!((a.total_blocks(), b.total_blocks()), (n, n + PIECE as u64));
}
