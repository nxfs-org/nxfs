// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Encrypted data blocks: what is done with the key of a subvolume
//! (ENCRYPTION 5 and 7).
//!
//! `no_std` + `alloc`, no randomness, no `std`. Cipher state lives on the heap
//! with fallible allocation, for the small stack of NexOS.

use zeroize::Zeroize;

use super::crypt::{
    NONCE_LEN, TAG_LEN, aes_256_gcm_siv_decrypt_detached, aes_256_gcm_siv_encrypt_detached,
};
use super::format::{BLOCK, Result};
use crate::error::NxfsError;
use crate::format::sealed::{data_aad, nonce};

pub use super::crypt::{DataKey, derive_data_key};

/// The nonce of a data block; `Invalid` for numbers that no block has.
pub fn data_nonce(logical_block: u64, write_generation: u64) -> Result<[u8; NONCE_LEN]> {
    nonce(logical_block, write_generation).map_err(|_| NxfsError::Invalid)
}

/// Encrypt a 4096-byte data block in place with AES-256-GCM-SIV, returning its
/// detached 16-byte authentication tag.
///
/// On any failure, `buf` is zeroized before returning the error so plaintext is
/// never left behind.
#[inline(never)]
pub fn seal_data_block(
    key: &DataKey,
    volume_uuid: &[u8; 16],
    root_id: u64,
    logical_block: u64,
    write_generation: u64,
    buf: &mut [u8; BLOCK],
) -> Result<[u8; TAG_LEN]> {
    let nonce = match data_nonce(logical_block, write_generation) {
        Ok(n) => n,
        Err(e) => {
            buf.zeroize();
            return Err(e);
        }
    };
    let aad = data_aad(volume_uuid, root_id, logical_block, write_generation);
    match aes_256_gcm_siv_encrypt_detached(key.as_bytes(), &nonce, &aad, buf) {
        Ok(tag) => Ok(tag),
        Err(e) => {
            buf.zeroize();
            Err(e)
        }
    }
}

/// Authenticate and decrypt a 4096-byte data block in place with
/// AES-256-GCM-SIV against its `tag`, which can be any 16 bytes.
///
/// On any error `buf` is zeroized before returning, so unauthenticated bytes are
/// never exposed.
#[inline(never)]
pub fn open_data_block(
    key: &DataKey,
    volume_uuid: &[u8; 16],
    root_id: u64,
    logical_block: u64,
    write_generation: u64,
    tag: &[u8; TAG_LEN],
    buf: &mut [u8; BLOCK],
) -> Result<()> {
    let Ok(nonce) = data_nonce(logical_block, write_generation) else {
        buf.zeroize();
        return Err(NxfsError::Corrupted);
    };
    let aad = data_aad(volume_uuid, root_id, logical_block, write_generation);
    match aes_256_gcm_siv_decrypt_detached(key.as_bytes(), &nonce, &aad, buf, tag) {
        Ok(()) => Ok(()),
        Err(NxfsError::NoMem) => {
            buf.zeroize();
            Err(NxfsError::NoMem)
        }
        Err(_) => {
            buf.zeroize();
            Err(NxfsError::Corrupted)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::crypt::{CIPHER_AES_256_GCM_SIV, KEY_LEN, MasterKey};
    use crate::format::{FIRST_DATA_BLOCK, MAX_GENERATION, MAX_TOTAL_BLOCKS};

    fn test_key(seed: u8) -> DataKey {
        let mut raw = [0u8; KEY_LEN];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = seed.wrapping_add((i as u8).wrapping_mul(13));
        }
        let master = MasterKey::from_bytes(&raw).unwrap();
        derive_data_key(&master, CIPHER_AES_256_GCM_SIV).unwrap()
    }

    #[test]
    fn data_nonce_bounds_and_encoding() {
        assert_eq!(data_nonce(FIRST_DATA_BLOCK - 1, 1), Err(NxfsError::Invalid));
        assert_eq!(data_nonce(0, 1), Err(NxfsError::Invalid));
        assert_eq!(data_nonce(1 << 48, 1), Err(NxfsError::Invalid));
        assert_eq!(data_nonce(FIRST_DATA_BLOCK, 0), Err(NxfsError::Invalid));
        assert_eq!(
            data_nonce(FIRST_DATA_BLOCK, 1 << 48),
            Err(NxfsError::Invalid)
        );

        let n = data_nonce(0x0000_0605_0403_0201, 0x0000_0c0b_0a09_0807).unwrap();
        assert_eq!(
            n,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            "nonce must be addr_le[..6] || gen_le[..6]"
        );
        // Max valid 48-bit values succeed.
        assert!(data_nonce(MAX_TOTAL_BLOCKS - 1, MAX_GENERATION).is_ok());
    }

    #[test]
    fn seal_open_roundtrip_and_tamper_zeroizes() {
        let key = test_key(0x3a);
        let other_key = test_key(0x9f);
        let uuid = [0x22u8; 16];
        let root_id = 257u64;
        let blk = 100u64;
        let write_gen = 7u64;

        let mut plain = [0u8; BLOCK];
        for (i, b) in plain.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(5);
        }
        let mut ct = plain;
        let tag = seal_data_block(&key, &uuid, root_id, blk, write_gen, &mut ct).unwrap();
        assert_ne!(ct, plain);
        assert_ne!(tag, [0u8; TAG_LEN]);

        let mut dec = ct;
        open_data_block(&key, &uuid, root_id, blk, write_gen, &tag, &mut dec).unwrap();
        assert_eq!(dec, plain);

        // Wrong key, wrong uuid, wrong root_id, wrong blk, wrong gen, flipped tag,
        // flipped ciphertext, and zero tag must all fail with Corrupted AND zeroize buf.
        let mut wrong_uuid = uuid;
        wrong_uuid[0] ^= 1;
        let mut bad_tag = tag;
        bad_tag[0] ^= 0x80;
        let mut bad_ct = ct;
        bad_ct[123] ^= 1;

        #[allow(clippy::type_complexity)]
        let cases: [(
            &DataKey,
            &[u8; 16],
            u64,
            u64,
            u64,
            &[u8; TAG_LEN],
            [u8; BLOCK],
        ); 8] = [
            (&other_key, &uuid, root_id, blk, write_gen, &tag, ct),
            (&key, &wrong_uuid, root_id, blk, write_gen, &tag, ct),
            (&key, &uuid, root_id + 1, blk, write_gen, &tag, ct),
            (&key, &uuid, root_id, blk + 1, write_gen, &tag, ct),
            (&key, &uuid, root_id, blk, write_gen + 1, &tag, ct),
            (&key, &uuid, root_id, blk, write_gen, &bad_tag, ct),
            (&key, &uuid, root_id, blk, write_gen, &tag, bad_ct),
            (&key, &uuid, root_id, blk, write_gen, &[0u8; TAG_LEN], ct),
        ];
        for (idx, (k, u, r, b, g, t, mut buf)) in cases.into_iter().enumerate() {
            assert_eq!(
                open_data_block(k, u, r, b, g, t, &mut buf),
                Err(NxfsError::Corrupted),
                "tamper case {idx} should fail"
            );
            assert_eq!(
                buf, [0u8; BLOCK],
                "tamper case {idx} must zeroize output buffer"
            );
        }
    }
}
