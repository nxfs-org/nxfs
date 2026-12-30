// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! The devices of a reference volume in one small file.
//!
//! `NXFSREF1`, the number of devices (u32), and for each device: its blocks (u64),
//! how many of them are not empty (u64), and for each of those its number (u64), the
//! length of what follows (u16), and the block, packed with LZ4 or as it is
//! (length 4096). Length 0: it is the same as an earlier one, whose device (u32) and
//! number (u64) follow. At the end the CRC32C of everything before it. Numbers are
//! little endian.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::lz4::{compress_block, decompress_block};
use crate::storage::{BLOCK_SIZE, BlockDevice, MemoryDisk, crc32c};

const MAGIC: &[u8; 8] = b"NXFSREF1";

pub(super) fn pack(devs: &[MemoryDisk]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend((devs.len() as u32).to_le_bytes());
    let mut seen = BTreeMap::new();
    for (i, d) in (0u32..).zip(devs) {
        out.extend(d.total_blocks().to_le_bytes());
        let at = out.len();
        out.extend([0; 8]);
        let mut used = 0u64;
        for b in 0..d.total_blocks() {
            let mut raw = [0; BLOCK_SIZE];
            d.read_block(b, &mut raw).unwrap();
            if raw == [0; BLOCK_SIZE] {
                continue;
            }
            used += 1;
            out.extend(b.to_le_bytes());
            if let Some((dev, at)) = seen.get(&raw) {
                out.extend(0u16.to_le_bytes());
                out.extend(u32::to_le_bytes(*dev));
                out.extend(u64::to_le_bytes(*at));
                continue;
            }
            seen.insert(raw, (i, b));
            let mut small = [0; BLOCK_SIZE - 1];
            let packed = match compress_block(&raw, &mut small) {
                Some(n) => &small[..n],
                None => &raw[..],
            };
            out.extend((packed.len() as u16).to_le_bytes());
            out.extend(packed);
        }
        out[at..at + 8].copy_from_slice(&used.to_le_bytes());
    }
    out.extend(crc32c(&out).to_le_bytes());
    out
}

pub(super) fn unpack(file: &[u8]) -> Vec<MemoryDisk> {
    let (body, sum) = file.split_at(file.len() - 4);
    assert_eq!(crc32c(body).to_le_bytes(), sum, "a damaged file");
    let mut rest = body;
    let mut take = |n: usize| {
        let (a, b) = rest.split_at(n);
        rest = b;
        a
    };
    assert_eq!(take(8), MAGIC);
    let count = u32::from_le_bytes(take(4).try_into().unwrap());
    let mut devs: Vec<MemoryDisk> = Vec::new();
    for _ in 0..count {
        let blocks = u64::from_le_bytes(take(8).try_into().unwrap());
        let used = u64::from_le_bytes(take(8).try_into().unwrap());
        devs.push(MemoryDisk::new(blocks as usize));
        for _ in 0..used {
            let b = u64::from_le_bytes(take(8).try_into().unwrap());
            let len = u16::from_le_bytes(take(2).try_into().unwrap());
            let mut raw = [0; BLOCK_SIZE];
            if len == 0 {
                let dev = u32::from_le_bytes(take(4).try_into().unwrap());
                let at = u64::from_le_bytes(take(8).try_into().unwrap());
                devs[dev as usize].read_block(at, &mut raw).unwrap();
            } else {
                match take(len.into()) {
                    all if all.len() == BLOCK_SIZE => raw.copy_from_slice(all),
                    small => assert_eq!(decompress_block(small, &mut raw), Ok(BLOCK_SIZE)),
                }
            }
            devs.last_mut().unwrap().write_block(b, &raw).unwrap();
        }
    }
    assert!(rest.is_empty());
    devs
}
