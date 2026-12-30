// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! What the cipher of an encrypted subvolume is given besides key and text:
//! names of the keys, nonces, additional data (ENCRYPTION 2, 3, 5, 6, 7). Keys
//! and the cipher itself are not here.
//!
//! Each of these is written once, here. If writing and reading made their own,
//! a fault in one of them would lock a volume.

use super::items::crypt::{CryptHeaderRef, KeySlotRef};
use super::node::OPEN_HEAD;
use super::{BLOCK, FIRST_DATA_BLOCK, MAX_GENERATION, MAX_TOTAL_BLOCKS, Result, must};
use alloc::collections::TryReserveError;
use alloc::vec::Vec;

pub const NONCE_LEN: usize = 12;
pub const NODE_AAD_LEN: usize = 10 + OPEN_HEAD - 8;
pub const DATA_AAD_LEN: usize = 50;

/// `info` of the keys that come from the master key; the number of the cipher
/// follows (`key_info`).
pub const NODE_KEY: &str = "nxfs-node";
pub const DATA_KEY: &str = "nxfs-data";
pub const NAME_KEY: &str = "nxfs-dirhash";
/// `info` of the slot key of a key file and of a recovery key.
pub const KEY_FILE_SLOT_KEY: &str = "nxfs-slot-keyfile";
pub const RECOVERY_SLOT_KEY: &str = "nxfs-slot-recovery";
/// What the master key authenticates, for the commitment in each slot.
pub const COMMITMENT: &str = "nxfs-commit";

/// `info` for one of the keys above and a cipher, in two parts. A wrong number
/// of the cipher so gives wrong keys, never the right key with a weaker cipher.
pub const fn key_info<'a>(name: &'a str, cipher: &'a [u8; 1]) -> [&'a [u8]; 2] {
    [name.as_bytes(), cipher]
}

/// The nonce of a node or a data block. Two different pairs never give the
/// same one, because both numbers are below 2^48.
pub fn nonce(block: u64, generation: u64) -> Result<[u8; NONCE_LEN]> {
    must(
        (FIRST_DATA_BLOCK..MAX_TOTAL_BLOCKS).contains(&block)
            && (1..=MAX_GENERATION).contains(&generation),
        "nonce: number too large",
    )?;
    let mut n = [0; NONCE_LEN];
    n[..6].copy_from_slice(&block.to_le_bytes()[..6]);
    n[6..].copy_from_slice(&generation.to_le_bytes()[..6]);
    Ok(n)
}

/// Additional data of a node: its open head, but for magic and CRC.
pub fn node_aad(node: &[u8; BLOCK]) -> [u8; NODE_AAD_LEN] {
    let mut aad = [0; NODE_AAD_LEN];
    aad[..10].copy_from_slice(b"NXFS-NODE1");
    aad[10..].copy_from_slice(&node[8..OPEN_HEAD]);
    aad
}

/// Additional data of a data block of the key owner `crypt_root`.
pub fn data_aad(
    volume_uuid: &[u8; 16],
    crypt_root: u64,
    block: u64,
    generation: u64,
) -> [u8; DATA_AAD_LEN] {
    let mut aad = [0; DATA_AAD_LEN];
    aad[..10].copy_from_slice(b"NXFS-DATA1");
    aad[10..26].copy_from_slice(volume_uuid);
    for (at, n) in [(26, crypt_root), (34, block), (42, generation)] {
        aad[at..at + 8].copy_from_slice(&n.to_le_bytes());
    }
    aad
}

/// Additional data of a key slot: the place, all of the header, and all of the
/// slot but for what the cipher makes (nonce, encrypted key, tag).
pub fn slot_aad(
    volume_uuid: &[u8; 16],
    crypt_root: u64,
    header: &CryptHeaderRef<'_>,
    slot: &KeySlotRef<'_>,
) -> core::result::Result<Vec<u8>, TryReserveError> {
    let (header, slot) = (header.bytes(), slot.bytes());
    let mut aad = Vec::new();
    aad.try_reserve_exact(36 + header.len() + slot.len())?;
    aad.extend_from_slice(b"NXFS-SLOT1");
    aad.extend_from_slice(volume_uuid);
    aad.extend_from_slice(&crypt_root.to_le_bytes());
    // (An item has at most 1967 bytes.)
    aad.extend_from_slice(&(header.len() as u16).to_le_bytes());
    aad.extend_from_slice(header);
    for part in [0..8, 20..24, 72..slot.len()] {
        aad.extend_from_slice(&slot[part]);
    }
    Ok(aad)
}
