// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The header in front of a compressed extent (NAMESPACE 2).

use super::items::file_extent::*;
use super::lz4_head::*;
use super::unlock_tests::random;
use super::*;

fn head(length: u32, compressed_len: u32) -> Vec<u8> {
    [length.to_le_bytes(), compressed_len.to_le_bytes()].concat()
}

/// Bytes of the LZ4 block that just fit into so many blocks.
const fn full(blocks: u32) -> u32 {
    blocks * 4096 - 8
}

#[test]
fn limits_of_a_compressed_extent() {
    let right =
        |length, compressed, blocks| match Lz4HeadRef::parse(&head(length, compressed), blocks) {
            Ok(h) => {
                assert_eq!((h.length(), h.compressed_len()), (length, compressed));
                true
            }
            Err(FormatError::Damaged(_)) => false,
            Err(e) => panic!("{e}"),
        };
    // Length of the content.
    assert!(right(8192, 1, 1) && right(65_536, 1, 1));
    assert!(!right(0, 1, 1) && !right(4096, 1, 1));
    assert!(!right(65_536 + 4096, 1, 1) && !right(0xffff_f000, 1, 1));
    assert!(!right(8193, 1, 1) && !right(12_287, 1, 1));
    // The LZ4 block, and the blocks of the extent.
    assert!(!right(65_536, 0, 1) && !right(65_536, 1, 0) && !right(65_536, 1, 2));
    assert!(right(65_536, full(1), 1) && !right(65_536, full(1), 2));
    assert!(right(65_536, full(1) + 1, 2) && !right(65_536, full(1) + 1, 1));
    // At least one block is saved.
    assert!(right(65_536, full(15), 15) && !right(65_536, full(15) + 1, 16));
    assert!(right(8192, full(1), 1) && !right(8192, full(1) + 1, 2));
    assert!(!right(65_536, u32::MAX, 1 << 20) && !right(65_536, u32::MAX, 1 << 20 | 1));
    assert!(Lz4HeadRef::parse(&head(8192, 1)[..7], 1).is_err());
}

#[test]
fn a_new_head_is_one_that_can_be_read() {
    assert_eq!(
        new_lz4_head(65_536, 5000).unwrap(),
        [0, 0, 1, 0, 0x88, 0x13, 0, 0]
    );
    for length in (0..=20).map(|n| n * 4096) {
        for blocks in 1..=20 {
            let made = |n| new_lz4_head(length, n).is_some();
            let may = (2..=16).contains(&(length / 4096)) && blocks < length / 4096;
            assert_eq!(made(full(blocks)), may, "{length} {blocks}");
            // The fewest bytes that need so many blocks.
            let least = full(blocks).saturating_sub(4095);
            assert_eq!(made(least.max(1)), may, "{length} {blocks}");
        }
    }
    assert!(new_lz4_head(8192, 0).is_none() && new_lz4_head(8192, u32::MAX).is_none());
    assert_eq!(lz4_extent_blocks(full(3)), 3);
    assert_eq!(lz4_extent_blocks(full(3) + 1), 4);
}

#[test]
fn a_file_maps_no_more_than_the_content() {
    let v = head(16_384, 100);
    let h = Lz4HeadRef::parse(&v, 1).unwrap();
    for (offset, length, right) in [
        (0, 16_384, true),
        (12_288, 4096, true),
        (12_288, 8192, false),
        (16_384, 4096, false),
        (0, 20_480, false),
        (u64::MAX - 4095, 4096, false),
    ] {
        let mut item = new_file_extent();
        FileExtentMut::over(&mut item)
            .unwrap()
            .set_offset(offset)
            .set_length(length);
        let e = FileExtentRef::over(&item).unwrap();
        assert_eq!(h.check_mapping(&e).is_ok(), right, "{offset} {length}");
    }
}

#[test]
fn the_lz4_block_behind_the_head() {
    let mut extent = head(8192, 5);
    extent.extend(b"block\0\0\0");
    let block = |b: &[u8]| {
        let h = Lz4HeadRef::parse(b, 1).unwrap();
        h.lz4_block().map(|b| b.to_vec())
    };
    assert_eq!(block(&extent).unwrap(), b"block");
    assert_eq!(block(&extent[..13]).unwrap(), b"block");
    assert_eq!(block(&extent[..12]), None);
    assert_eq!(block(&extent[..8]), None);
}

#[test]
fn random_heads() {
    let mut random = random();
    let mut good = 0;
    for _ in 0..50_000 {
        let length = match random() % 3 {
            0 => random() as u32,
            _ => (random() as u32 % 20) * 4096,
        };
        let compressed = random() as u32 >> (random() % 32);
        let b = head(length, compressed);
        for blocks in [lz4_extent_blocks(compressed), random() as u64] {
            let Ok(h) = Lz4HeadRef::parse(&b[..random() % 9], blocks)
                .or_else(|_| Lz4HeadRef::parse(&b, blocks))
            else {
                continue;
            };
            good += 1;
            assert!(blocks < u64::from(h.length()) / 4096 && h.length() <= 65_536);
            assert_eq!(new_lz4_head(length, compressed).unwrap()[..], b);
        }
    }
    assert!(good > 1000, "{good}");
}
