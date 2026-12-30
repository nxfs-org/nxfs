// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Every value of docs/v1/VECTORS.md that this module can compute. The test
// reads the text itself, so text and code cannot drift apart.

use super::items::crypt::*;
use super::sealed::*;
use super::slot::{SessionInput, session_id, subvol_uuid};
use super::*;
use crate::engine::crypt::{
    MasterKey, aes_256_gcm_siv_decrypt_detached, aes_256_gcm_siv_encrypt_detached,
    compute_key_commitment, hkdf_sha256,
};
use crate::engine::format::{siphash24, siphash24_two};
use crate::gf256::{gf_mul, gf_pow2};
use crate::storage::crc32c;

const VECTORS: &str = include_str!("../../docs/v1/VECTORS.md");

fn hex(row: &str) -> &str {
    let line = VECTORS
        .lines()
        .find(|l| l.starts_with(row))
        .unwrap_or_else(|| panic!("no {row}"));
    line.rsplit('`').nth(1).unwrap()
}

pub(super) fn value(row: &str) -> u64 {
    u64::from_str_radix(hex(row), 16).unwrap()
}

pub(super) fn bytes<const N: usize>(row: &str) -> [u8; N] {
    let hex = hex(row);
    assert_eq!(hex.len(), 2 * N, "{row}");
    core::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
}

fn up<const N: usize>(from: u8) -> [u8; N] {
    core::array::from_fn(|i| from + i as u8)
}

const LOW_63: u64 = u64::MAX >> 1;

#[test]
fn checksums() {
    for (row, data) in [
        ("| CRC32C | ASCII", b"123456789".to_vec()),
        ("| CRC32C | 4096 bytes 00", vec![0; 4096]),
        ("| CRC32C | 32 bytes ff", vec![0xff; 32]),
    ] {
        assert_eq!(u64::from(crc32c(&data)), value(row), "{row}");
    }
}

#[test]
fn hashes_of_names() {
    let key = up::<16>(0);
    assert_eq!(siphash24(&key, &up::<15>(0)), value("| SipHash-2-4"));
    for (row, prefix, name) in [
        ("| name, key", "", "a"),
        ("| name | `hello", "", "hello.txt"),
        ("| attribute", "x:", "user.x"),
    ] {
        let h = siphash24_two(&key, prefix.as_bytes(), name.as_bytes());
        assert_eq!(h & LOW_63, value(row), "{row}");
    }
    let h = siphash24_two(&key, &256u64.to_le_bytes(), b"a");
    assert_eq!(h & LOW_63, value("| INODE_EXTREF"));
}

#[test]
fn ids() {
    let empty = [0; 4092];
    assert_eq!(siphash24(b"nxfs-commit-id-1", &empty), value("| commit id"));
    let s = SessionInput {
        commit_id: 0,
        public_uuid: up(0x10),
        device_uuids: &[up(0x20)],
        seconds: 1000,
        nanos: 5,
        extra: b"abc",
    };
    assert_eq!(session_id(&s), value("| session_id"));
    let u = subvol_uuid(1, 9, 2, 257);
    assert_eq!(get_u64(&u, 0), value("| subvol_uuid, first"));
    assert_eq!(get_u64(&u, 8), value("| subvol_uuid, last"));
}

const CIPHER: u8 = CIPHER_AES_256_GCM_SIV;

fn derived<const N: usize>(from: &[u8], info: &[u8]) -> [u8; N] {
    let mut key = [0; N];
    hkdf_sha256(None, from, &[info], &mut key).unwrap();
    key
}

#[test]
fn keys_from_the_master_key() {
    let master = up::<32>(0x40);
    let key = |name| derived::<32>(&master, &key_info(name, &[CIPHER]).concat());
    assert_eq!(key(NODE_KEY), bytes("| key for nodes"));
    assert_eq!(key(DATA_KEY), bytes("| key for data"));
    let names: [u8; 16] = derived(&master, &key_info(NAME_KEY, &[CIPHER]).concat());
    assert_eq!(names, bytes("| key for names"));
    // Another cipher has other keys.
    assert_ne!(
        derived::<32>(&master, &key_info(NODE_KEY, &[2]).concat()),
        key(NODE_KEY)
    );
}

/// The slot of the vectors, and that everything in it is proven.
#[test]
fn a_key_slot() {
    let (uuid, master) = (up::<16>(0x10), up::<32>(0x40));
    let mut header = CryptHeaderRef::blank();
    CryptHeaderMut::over(&mut header)
        .unwrap()
        .set_version(CRYPT_VERSION)
        .set_cipher(CIPHER);
    let mut slot = KeySlotRef::blank();
    KeySlotMut::over(&mut slot)
        .unwrap()
        .set_version(CRYPT_VERSION)
        .set_kind(SLOT_RECOVERY)
        .set_fixed_len(KeySlotRef::LEN as u16)
        .set_nonce(up(0xa0))
        .set_commitment(compute_key_commitment(&MasterKey::from_bytes(&master).unwrap()).unwrap());
    let aad = |root, header: &[u8], slot: &[u8]| {
        slot_aad(
            &uuid,
            root,
            &CryptHeaderRef::parse(header).unwrap(),
            &KeySlotRef::over(slot).unwrap(),
        )
        .unwrap()
    };
    let key: [u8; 32] = derived(&up::<32>(0x60), RECOVERY_SLOT_KEY.as_bytes());
    let mine = aad(257, &header, &slot);
    assert_eq!(mine.len(), 88);
    let mut wrapped = master;
    let tag = aes_256_gcm_siv_encrypt_detached(&key, &up(0xa0), &mine, &mut wrapped).unwrap();
    assert_eq!(tag, bytes("| slot of type 3"));
    KeySlotMut::over(&mut slot)
        .unwrap()
        .set_wrapped_key(wrapped)
        .set_tag(tag);
    // What the cipher makes changes nothing.
    assert_eq!(aad(257, &header, &slot), mine);

    let opens = |aad: &[u8]| {
        let mut k = wrapped;
        aes_256_gcm_siv_decrypt_detached(&key, &up(0xa0), aad, &mut k, &tag).is_ok()
    };
    assert!(opens(&mine));
    assert!(!opens(&aad(258, &header, &slot)));
    // Each byte of the slot, and what a later version puts behind it, is in
    // the additional data, or is nonce, key or tag.
    for at in 0..slot.len() {
        let mut other = slot.clone();
        other[at] ^= 1;
        let made_by_the_cipher = (8..20).contains(&at) || (24..72).contains(&at);
        assert_eq!(
            opens(&aad(257, &header, &other)),
            made_by_the_cipher,
            "{at}"
        );
    }
    let longer = [slot.as_slice(), &[0]].concat();
    assert!(!opens(&aad(257, &header, &longer)));
    for at in 1..header.len() {
        let mut other = header.clone();
        other[at] ^= 1;
        assert!(!opens(&aad(257, &other, &slot)), "header {at}");
    }
    let longer = [header.as_slice(), &[0]].concat();
    assert_ne!(aad(257, &longer, &slot), mine);
}

#[test]
fn a_data_block() {
    let key: [u8; 32] = bytes("| key for data");
    let mut b = [0; BLOCK];
    b[..6].copy_from_slice(b"hello\n");
    let aad = data_aad(&up(0x10), 257, 2000, 7);
    let nonce = nonce(2000, 7).unwrap();
    let tag = aes_256_gcm_siv_encrypt_detached(&key, &nonce, &aad, &mut b).unwrap();
    assert_eq!(tag, bytes("| data block 2000"));
    assert_eq!(u64::from(crc32c(&b)), value("| the same: CRC"));
}

#[test]
fn nonces_do_not_wrap() {
    let most = (1 << 48) - 1;
    assert_eq!(
        nonce(most, 1).unwrap(),
        [255, 255, 255, 255, 255, 255, 1, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        nonce(64, most).unwrap(),
        [64, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255]
    );
    for (block, generation) in [(1 << 48, 1), (63, 1), (64, 0), (64, 1 << 48), (u64::MAX, 1)] {
        assert!(nonce(block, generation).is_err(), "{block} {generation}");
    }
}

/// P is the XOR, Q the sum of 2^c times column c, in the field of POOLS 3.
#[test]
fn a_row_of_raid_z() {
    for columns in [[1u8, 2, 4], [0x80; 3]] {
        let row = columns.map(|c| alloc::format!("`{c:02x}`")).join(", ");
        let line = VECTORS
            .lines()
            .find(|l| l.starts_with(&alloc::format!("| {row} |")))
            .unwrap();
        let p = columns.iter().fold(0, |p, c| p ^ c);
        let q = (0..)
            .zip(columns)
            .fold(0, |q, (i, c)| q ^ gf_mul(gf_pow2(i), c));
        assert!(
            line.ends_with(&alloc::format!("| `{p:02x}` | `{q:02x}` |")),
            "{line}"
        );
    }
}
