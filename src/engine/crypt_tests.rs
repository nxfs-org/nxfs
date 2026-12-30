// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Keys and key slots of encrypted subvolumes (ENCRYPTION 2 to 4): known
//! answers of the cipher and of HKDF, what a slot proves, rules of the volume
//! interface, `check`, and that all of it is there after a new mount.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::closed_node::derive_node_key;
use super::crypt::KEY_LEN;
use super::crypt::*;
use super::crypt_store_tests::vol_features;
use super::format::*;
use super::fs::*;
use super::fs_tests::{clean, vol};
use super::tests::UUID;
use crate::error::NxfsError;
use crate::format::items::crypt::{CryptHeaderRef, KeySlotMut, KeySlotRef};
use crate::format::registry::ENCRYPTION_FEATURE;
use crate::format::sealed::slot_aad;
use crate::storage::{BlockDevice, MemoryDisk};

fn remount(v: Volume<MemoryDisk>) -> Volume<MemoryDisk> {
    let now = v.now();
    Volume::mount(v.into_dev(), false, now).unwrap()
}

pub(super) fn test_master(seed: u8) -> MasterKey {
    let mut b = [0u8; KEY_LEN];
    for (i, x) in b.iter_mut().enumerate() {
        *x = seed.wrapping_add((i as u8).wrapping_mul(13));
    }
    MasterKey::from_bytes(&b).unwrap()
}

/// The header of a new subvolume.
fn hdr() -> RootHeader {
    RootHeader::new().unwrap()
}

fn unwrap_raw(
    uuid: &[u8; 16],
    root: u64,
    hdr: &RootHeader,
    (index, raw): (u8, &[u8]),
    key: &SlotKey,
) -> Result<MasterKey> {
    unwrap_slot(uuid, root, hdr, &CryptSlot::new(index, raw.to_vec()), key)
}

/// Writes `raw` over the item `(id, CRYPT_ROOT, offset)`; `None` removes it.
fn put_crypt(v: &mut Volume<MemoryDisk>, id: u64, offset: u64, raw: Option<&[u8]>) {
    let key = Key::new(id, T_CRYPT_ROOT, offset);
    v.store.begin().unwrap();
    match raw {
        Some(raw) => v.store.insert(ROOT_TREE, key, raw).unwrap(),
        None => assert!(v.store.delete(ROOT_TREE, &key).unwrap()),
    };
    v.store.commit((2000, 0)).unwrap();
}

fn get_crypt(v: &mut Volume<MemoryDisk>, id: u64, offset: u64) -> Vec<u8> {
    let key = Key::new(id, T_CRYPT_ROOT, offset);
    v.store.get(ROOT_TREE, &key).unwrap().unwrap()
}

fn problem(v: &mut Volume<MemoryDisk>, what: &str) {
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains(what)),
        "{what}: {:?}",
        r.problems
    );
}

fn test_passphrase_slot(seed: u8) -> NewSlot {
    let mut sk = [0u8; KEY_LEN];
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    for (i, x) in sk.iter_mut().enumerate() {
        *x = seed ^ (i as u8).wrapping_mul(7);
    }
    for (i, x) in salt.iter_mut().enumerate() {
        *x = seed.wrapping_add(i as u8);
    }
    for (i, x) in nonce.iter_mut().enumerate() {
        *x = seed.wrapping_mul(3).wrapping_add(i as u8);
    }
    NewSlot {
        slot_key: SlotKey::from_bytes(SlotType::Passphrase, &sk).unwrap(),
        kdf: KdfParams::Argon2id(Argon2Params {
            m_cost_kib: 8 * 1024,
            t_cost: 3,
            lanes: 1,
            salt,
        }),
        nonce,
    }
}

pub(super) fn test_keyfile_slot(seed: u8) -> NewSlot {
    let file_bytes = [seed; 64];
    let mut nonce = [0u8; NONCE_LEN];
    for (i, x) in nonce.iter_mut().enumerate() {
        *x = seed.wrapping_add(0x40).wrapping_add(i as u8);
    }
    NewSlot {
        slot_key: derive_keyfile_slot_key(&file_bytes).unwrap(),
        kdf: KdfParams::None,
        nonce,
    }
}

pub(super) fn test_recovery_slot(seed: u8) -> NewSlot {
    let raw = [seed; KEY_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    for (i, x) in nonce.iter_mut().enumerate() {
        *x = seed.wrapping_add(0x80).wrapping_add(i as u8);
    }
    NewSlot {
        slot_key: derive_recovery_slot_key(&raw).unwrap(),
        kdf: KdfParams::None,
        nonce,
    }
}

#[test]
fn bad_key_errno_round_trips() {
    assert_eq!(NxfsError::BadKey.errno(), 129);
    assert_eq!(NxfsError::from(129), NxfsError::BadKey);
    assert_eq!(format!("{}", NxfsError::BadKey), "wrong key");
}

#[test]
fn rfc8452_aes_256_gcm_siv_known_answer_vectors() {
    // RFC 8452 Appendix C.2: AEAD_AES_256_GCM_SIV vectors.
    struct VecCase<'a> {
        key: &'a [u8; 32],
        nonce: &'a [u8; 12],
        aad: &'a [u8],
        pt: &'a [u8],
        ct_and_tag: &'a [u8],
    }

    let cases = [
        VecCase {
            key: b"\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
                   \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            nonce: b"\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            aad: b"",
            pt: b"\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
                  \x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            ct_and_tag: b"\x4a\x6a\x9d\xb4\xc8\xc6\x54\x92\x01\xb9\xed\xb5\x30\x06\xcb\xa8\
                          \x21\xec\x9c\xf8\x50\x94\x8a\x7c\x86\xc6\x8a\xc7\x53\x9d\x02\x7f\
                          \xe8\x19\xe6\x3a\xbc\xd0\x20\xb0\x06\xa9\x76\x39\x76\x32\xeb\x5d",
        },
        VecCase {
            key: b"\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
                   \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            nonce: b"\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            aad: b"\x01",
            pt: b"\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
                  \x03\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            ct_and_tag: b"\x07\xda\xd3\x64\xbf\xc2\xb9\xda\x89\x11\x6d\x7b\xef\x6d\xaa\xaf\
                          \x6f\x25\x55\x10\xaa\x65\x4f\x92\x0a\xc8\x1b\x94\xe8\xba\xd3\x65\
                          \xae\xa1\xba\xd1\x27\x02\xe1\x96\x56\x04\x37\x4a\xab\x96\xdb\xbc",
        },
        VecCase {
            key: b"\xa4\x41\x02\x95\x2e\xf9\x4b\x02\xb8\x05\x24\x9b\xac\x80\xe6\xf6\
                   \x14\x55\xbf\xac\x83\x08\xa2\xd4\x0d\x8c\x84\x51\x17\x80\x82\x35",
            nonce: b"\x5c\x9e\x94\x0f\xea\x2f\x58\x29\x50\xa7\x0d\x5a",
            aad: b"\x0d\xa5\x52\x10\xcc\x1c\x1b\x0a\xbd\xe3\xb2\xf2\x04\xd1\xe9\xf8\
                   \xb0\x6b\xc4\x7f",
            pt: b"\x1d\xb2\x31\x6f\xd5\x68\x37\x8d\xa1\x07\xb5\x2b",
            ct_and_tag: b"\x8d\xbe\xb9\xf7\x25\x5b\xf5\x76\x9d\xd5\x66\x92\
                          \x40\x40\x99\xc2\x58\x7f\x64\x97\x9f\x21\x82\x67\x06\xd4\x97\xd5",
        },
    ];

    for c in cases {
        let mut buf = c.pt.to_vec();
        let tag = aes_256_gcm_siv_encrypt_detached(c.key, c.nonce, c.aad, &mut buf).unwrap();
        let mut combined = buf.clone();
        combined.extend_from_slice(&tag);
        assert_eq!(combined.as_slice(), c.ct_and_tag);

        aes_256_gcm_siv_decrypt_detached(c.key, c.nonce, c.aad, &mut buf, &tag).unwrap();
        assert_eq!(buf.as_slice(), c.pt);
    }
}

#[test]
fn rfc5869_hkdf_sha256_test_case_1_and_subkey_derivation() {
    // RFC 5869 A.1 Test Case 1 (SHA-256).
    let ikm = [0x0bu8; 22];
    let salt: [u8; 13] = core::array::from_fn(|i| i as u8);
    let info: [u8; 10] = core::array::from_fn(|i| 0xf0 + i as u8);
    let expected = b"\x3c\xb2\x5f\x25\xfa\xac\xd5\x7a\x90\x43\x4f\x64\xd0\x36\x2f\x2a\
                     \x2d\x2d\x0a\x90\xcf\x1a\x5a\x4c\x5d\xb0\x2d\x56\xec\xc4\xc5\xbf\
                     \x34\x00\x72\x08\xd5\xb8\x87\x18\x58\x65";
    let mut okm = [0u8; 42];
    hkdf_sha256(Some(&salt), &ikm, &[&info[..3], &info[3..]], &mut okm).unwrap();
    assert_eq!(&okm[..], expected);

    // Each key has a name of its own, and another one with another cipher.
    // (Their values are in VECTORS.md.)
    let master = test_master(0x42);
    let data = |cipher| *derive_data_key(&master, cipher).unwrap().as_bytes();
    let node = |cipher| *derive_node_key(&master, cipher).unwrap().as_bytes();
    let name = |cipher| *derive_name_key(&master, cipher).unwrap().as_bytes();
    assert_eq!(data(1), data(1));
    assert_ne!(data(1), data(2));
    assert_ne!(node(1), node(2));
    assert_ne!(name(1), name(2));
    assert_ne!(data(1), node(1));
    assert_ne!(data(1)[..DIRHASH_KEY_LEN], name(1));
    assert_ne!(&data(1), master.as_bytes());

    // Debug must never reveal key bytes.
    assert_eq!(format!("{master:?}"), "MasterKey([REDACTED])");

    // Key-file minimum length & domain separation from recovery key.
    assert_eq!(
        derive_keyfile_slot_key(&[1u8; 31]).unwrap_err(),
        NxfsError::Invalid
    );
    let raw = [0x99u8; 32];
    let kf = derive_keyfile_slot_key(&raw).unwrap();
    let rk = derive_recovery_slot_key(&raw).unwrap();
    assert_ne!(kf.as_bytes(), rk.as_bytes());
}

#[test]
fn a_slot_proves_its_place_and_each_of_its_bytes() {
    let uuid = [0x12u8; 16];
    let root = 257u64;
    let master = test_master(0xab);
    let bad = |r: Result<MasterKey>, what: &str| {
        assert_eq!(r.unwrap_err(), NxfsError::BadKey, "{what}");
    };
    for (idx, spec, len) in [
        (0u8, test_passphrase_slot(1), 148),
        (1u8, test_keyfile_slot(2), 104),
        (2u8, test_recovery_slot(3), 104),
    ] {
        let raw = wrap_slot(&uuid, root, &hdr(), idx, &spec, &master).unwrap();
        assert_eq!(raw.len(), len);
        let key = &spec.slot_key;
        let got = unwrap_raw(&uuid, root, &hdr(), (idx, &raw), key).unwrap();
        assert_eq!(got.as_bytes(), master.as_bytes());

        // The key: other bytes, or for another type.
        let mut wrong = *key.as_bytes();
        wrong[0] ^= 1;
        let wrong = SlotKey::from_bytes(spec.slot_type(), &wrong).unwrap();
        bad(
            unwrap_raw(&uuid, root, &hdr(), (idx, &raw), &wrong),
            "other key",
        );
        for ty in [SlotType::Passphrase, SlotType::KeyFile, SlotType::Recovery] {
            if ty != spec.slot_type() {
                let key = SlotKey::from_bytes(ty, key.as_bytes()).unwrap();
                bad(
                    unwrap_raw(&uuid, root, &hdr(), (idx, &raw), &key),
                    "key of another type",
                );
                // Also when the slot says that it is of this type.
                let mut raw = raw.clone();
                raw[2] = ty.as_u8();
                bad(
                    unwrap_raw(&uuid, root, &hdr(), (idx, &raw), &key),
                    "slot of another type",
                );
            }
        }

        // The slot: each byte, and what a later version puts behind it.
        for at in 0..raw.len() {
            let mut raw = raw.clone();
            raw[at] ^= 1;
            bad(
                unwrap_raw(&uuid, root, &hdr(), (idx, &raw), key),
                &format!("byte {at}"),
            );
        }
        let mut longer = [raw.as_slice(), &[0]].concat();
        let params = (longer.len() - 104) as u16;
        KeySlotMut::over(&mut longer)
            .unwrap()
            .set_params_len(params);
        bad(
            unwrap_raw(&uuid, root, &hdr(), (idx, &longer), key),
            "longer",
        );

        // The place: volume, subvolume, index.
        let mut other = uuid;
        other[0] ^= 1;
        bad(
            unwrap_raw(&other, root, &hdr(), (idx, &raw), key),
            "other volume",
        );
        bad(
            unwrap_raw(&uuid, root + 1, &hdr(), (idx, &raw), key),
            "other subvolume",
        );
        bad(
            unwrap_raw(&uuid, root, &hdr(), (idx + 1, &raw), key),
            "other index",
        );
        let mut moved = raw.clone();
        moved[1] = idx + 1;
        bad(
            unwrap_raw(&uuid, root, &hdr(), (idx + 1, &moved), key),
            "moved",
        );

        // The header: reserved bytes, and what a later version puts behind it.
        for at in 2..8 {
            let mut b = hdr().raw().to_vec();
            b[at] ^= 1;
            let h = RootHeader::parse(b).unwrap();
            bad(
                unwrap_raw(&uuid, root, &h, (idx, &raw), key),
                &format!("header {at}"),
            );
        }
        let h = RootHeader::parse([hdr().raw(), &[0]].concat()).unwrap();
        bad(
            unwrap_raw(&uuid, root, &h, (idx, &raw), key),
            "longer header",
        );
        // A slot made for such a header opens with it.
        let raw = wrap_slot(&uuid, root, &h, idx, &spec, &master).unwrap();
        unwrap_raw(&uuid, root, &h, (idx, &raw), key).unwrap();
    }
}

#[test]
fn headers_and_slots_of_later_versions() {
    let b = hdr().raw().to_vec();
    assert_eq!(b, [1, CIPHER_AES_256_GCM_SIV, 0, 0, 0, 0, 0, 0]);
    let parse = |b: &[u8]| RootHeader::parse(b.to_vec());
    assert_eq!(parse(&b), Ok(hdr()));
    assert_eq!(parse(&[]), Err(NxfsError::Corrupted));
    assert_eq!(parse(&b[..7]), Err(NxfsError::Corrupted));
    assert_eq!(parse(&[0; 8]), Err(NxfsError::Corrupted));
    assert_eq!(
        parse(&[2, 1, 0, 0, 0, 0, 0, 0]),
        Err(NxfsError::NotSupported)
    );

    // An unknown cipher can be listed, not used.
    let other = parse(&[1, 2, 0, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(other.cipher(), 2);
    let (uuid, master) = ([0x22; 16], test_master(0x55));
    let spec = test_keyfile_slot(20);
    let made = wrap_slot(&uuid, 257, &other, 0, &spec, &master);
    assert_eq!(made, Err(NxfsError::NotSupported));
    let raw = wrap_slot(&uuid, 257, &hdr(), 0, &spec, &master).unwrap();
    let opened = unwrap_raw(&uuid, 257, &other, (0, &raw), &spec.slot_key);
    assert_eq!(opened.unwrap_err(), NxfsError::NotSupported);

    // What can be told about a slot.
    let info = |raw: &[u8]| CryptSlot::new(0, raw.to_vec()).info();
    let known = info(&raw);
    assert_eq!(
        (known.slot_type, known.damaged),
        (Some(SlotType::KeyFile), false)
    );
    for (at, value) in [(0, 2), (2, 4), (2, 99)] {
        let mut b = raw.clone();
        b[at] = value;
        let i = info(&b);
        assert_eq!((i.slot_type, i.damaged), (None, false), "{at} {value}");
    }
    for (at, value) in [(0, 0), (1, 1), (2, 0), (4, 103), (6, 1)] {
        let mut b = raw.clone();
        b[at] = value;
        let i = info(&b);
        assert_eq!((i.slot_type, i.damaged), (None, true), "{at} {value}");
    }
    assert!(info(&raw[..103]).damaged);
    assert!(info(&[]).damaged);
    let spec = test_passphrase_slot(10);
    let raw = wrap_slot(&uuid, 257, &hdr(), 0, &spec, &master).unwrap();
    assert_eq!(info(&raw).kdf, spec.kdf);
}

#[test]
fn crypt_create_rules_and_incompat_bit_lifecycle() {
    let mut v = vol(4096, 1024);
    assert!(!v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));

    let master = test_master(0x11);

    // No recovery slot -> refused.
    assert_eq!(
        v.crypt_create(
            b"bad1",
            &master,
            &[test_passphrase_slot(1), test_keyfile_slot(2)]
        ),
        Err(NxfsError::Invalid)
    );
    // Only a recovery slot (no other slot) -> refused.
    assert_eq!(
        v.crypt_create(b"bad2", &master, &[test_recovery_slot(1)]),
        Err(NxfsError::Invalid)
    );
    // Two recovery slots -> refused.
    assert_eq!(
        v.crypt_create(
            b"bad3",
            &master,
            &[
                test_keyfile_slot(1),
                test_recovery_slot(2),
                test_recovery_slot(3)
            ]
        ),
        Err(NxfsError::Invalid)
    );
    // 9 slots -> refused.
    let nine: Vec<NewSlot> = (0..8u8)
        .map(test_keyfile_slot)
        .chain(core::iter::once(test_recovery_slot(99)))
        .collect();
    assert_eq!(
        v.crypt_create(b"bad4", &master, &nine),
        Err(NxfsError::Invalid)
    );
    // Not used after refused creates.
    assert!(!v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));

    // Valid creation sets the bit of the feature in both copies of the slot.
    let unknown_flag = CRYPT_FLAG_LZ4 | 2;
    let two = || [test_keyfile_slot(1), test_recovery_slot(2)];
    assert_eq!(
        v.crypt_create_with(b"bad5", &master, &two(), unknown_flag, (0, 0)),
        Err(NxfsError::Invalid)
    );
    let kf_slot = test_keyfile_slot(10);
    let rec_slot = test_recovery_slot(20);
    let kf_key = derive_keyfile_slot_key(&[10u8; 64]).unwrap();
    let rec_key = derive_recovery_slot_key(&[20u8; KEY_LEN]).unwrap();
    let id = v
        .crypt_create_with(
            b"vault",
            &master,
            &[kf_slot, rec_slot],
            CRYPT_FLAG_LZ4,
            (1000, 100),
        )
        .unwrap();

    assert!(v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));
    let total = v.store.committed.total_blocks;
    for b in slot_blocks(total, v.store.generation()) {
        let mut raw = [0u8; BLOCK];
        v.store.dev.read_block(b, &mut raw).unwrap();
        let slot = CommitSlot::decode(&raw, &UUID).unwrap();
        assert!(slot.incompat.has(ENCRYPTION_FEATURE.bit));
        assert_eq!(slot.counts.encrypted, 1);
    }

    // Duplicate name -> Exist.
    assert_eq!(
        v.crypt_create(
            b"vault",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)]
        ),
        Err(NxfsError::Exist)
    );

    // list_subvols marks it encrypted.
    let subs = v.list_subvols().unwrap();
    let enc_info = subs.iter().find(|s| s.id == id).unwrap();
    assert!(enc_info.encrypted);
    assert_eq!(enc_info.name, b"vault");
    assert!(
        !subs
            .iter()
            .find(|s| s.id == FIRST_SUBVOL)
            .unwrap()
            .encrypted
    );

    // Unlock check succeeds with both keys and fails with a wrong key.
    let u0 = v.crypt_unlock_check(id, &kf_key).unwrap();
    assert_eq!((u0.root(), u0.slot_index()), (id, 0));
    assert_eq!(u0.master().as_bytes(), master.as_bytes());
    let u1 = v.crypt_unlock_check(id, &rec_key).unwrap();
    assert_eq!(u1.slot_index(), 1);
    assert_eq!(u1.master().as_bytes(), master.as_bytes());
    let wrong = derive_keyfile_slot_key(&[99u8; 64]).unwrap();
    assert_eq!(
        v.crypt_unlock_check(id, &wrong).unwrap_err(),
        NxfsError::BadKey
    );

    // Whether it is compressed is told by its tree only.
    assert_eq!(v.crypt_root_flags(id), Ok(None));
    assert_eq!(v.crypt_cipher(id), Ok(CIPHER_AES_256_GCM_SIV));

    // Mounting it selects it; its root belongs to the given owner.
    v.crypt_mount(&u0).unwrap();
    assert_eq!(v.crypt_root_flags(id), Ok(Some(CRYPT_FLAG_LZ4)));
    assert_eq!(v.selected_subvol(), id);
    let root = v.root().unwrap();
    let attr = v.getattr(root).unwrap();
    assert_eq!((attr.uid, attr.gid), (1000, 100));
    v.select_subvol(FIRST_SUBVOL).unwrap();
    v.crypt_lock(id).unwrap();

    // fsck clean and reports "encrypted, contents not checked".
    let r = v.check();
    assert!(r.ok(), "{:#?}", r.problems);
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("encrypted, contents not checked")),
        "{:?}",
        r.notes
    );
}

#[test]
fn crypt_add_remove_slots_and_remount_persistence() {
    let mut v = vol(4096, 1024);
    let master = test_master(0x77);
    let id = v
        .crypt_create(
            b"data",
            &master,
            &[test_passphrase_slot(1), test_recovery_slot(2)],
        )
        .unwrap();
    clean(&mut v);
    // Slot changes need an engine-made unlock token (recovery key, seed 2).
    let u = v
        .crypt_unlock_check(id, &derive_recovery_slot_key(&[2u8; KEY_LEN]).unwrap())
        .unwrap();

    // Cannot remove recovery slot (index 1) or last non-recovery slot (index 0).
    assert_eq!(v.crypt_remove_slot(&u, 1), Err(NxfsError::Invalid));
    assert_eq!(v.crypt_remove_slot(&u, 0), Err(NxfsError::Invalid));
    assert_eq!(v.crypt_remove_slot(&u, 5), Err(NxfsError::NotFound));
    assert_eq!(v.crypt_remove_slot(&u, 8), Err(NxfsError::Invalid));

    // Cannot add a second recovery slot.
    assert_eq!(
        v.crypt_add_slot(&u, &test_recovery_slot(9)),
        Err(NxfsError::Invalid)
    );

    // Add 6 more slots to reach the max of 8.
    for s in 10..16u8 {
        let idx = v.crypt_add_slot(&u, &test_keyfile_slot(s)).unwrap();
        assert_eq!(idx, s - 8);
    }
    assert_eq!(v.crypt_list_slots(id).unwrap().len(), MAX_SLOTS);
    // 9th slot is refused.
    assert_eq!(
        v.crypt_add_slot(&u, &test_keyfile_slot(99)),
        Err(NxfsError::Invalid)
    );
    clean(&mut v);

    // Remove slot 0 (passphrase) and slot 3 (keyfile 11); recovery slot 1 stays protected.
    v.crypt_remove_slot(&u, 0).unwrap();
    v.crypt_remove_slot(&u, 3).unwrap();
    assert_eq!(v.crypt_remove_slot(&u, 1), Err(NxfsError::Invalid));
    clean(&mut v);

    // Adding a slot reuses the lowest free index (0).
    let reused = v.crypt_add_slot(&u, &test_keyfile_slot(50)).unwrap();
    assert_eq!(reused, 0);
    clean(&mut v);

    // Remount persistence.
    let mut v = remount(v);
    clean(&mut v);
    let slots = v.crypt_list_slots(id).unwrap();
    assert_eq!(slots.len(), 7);
    assert!(
        slots
            .iter()
            .any(|s| s.index == 0 && s.slot_type == Some(SlotType::KeyFile))
    );
    assert!(
        slots
            .iter()
            .any(|s| s.index == 1 && s.slot_type == Some(SlotType::Recovery))
    );
    assert!(!slots.iter().any(|s| s.index == 3));

    // Slot 0 (seed 50) unlocks; removed seed 11 fails with BadKey.
    let k50 = derive_keyfile_slot_key(&[50u8; 64]).unwrap();
    let m = v.crypt_unlock_check(id, &k50).unwrap();
    assert_eq!(m.slot_index(), 0);
    assert_eq!(m.master().as_bytes(), master.as_bytes());
    let k11 = derive_keyfile_slot_key(&[11u8; 64]).unwrap();
    assert_eq!(
        v.crypt_unlock_check(id, &k11).unwrap_err(),
        NxfsError::BadKey
    );
}

#[test]
fn delete_subvol_cleans_crypt_root_and_keeps_incompat() {
    let mut v = vol(4096, 1024);
    let master = test_master(0x33);
    let id = v
        .crypt_create(
            b"ephemeral",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();
    assert!(
        v.store
            .get(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 0))
            .unwrap()
            .is_some()
    );

    v.delete_subvol(id).unwrap();
    assert!(
        v.store
            .get(ROOT_TREE, &Key::new(id, T_SUBVOL, 0))
            .unwrap()
            .is_none()
    );
    // Header AND all slot items must be removed.
    assert!(
        v.store
            .range(
                ROOT_TREE,
                Key::new(id, T_CRYPT_ROOT, 0),
                Key::new(id, T_CRYPT_ROOT + 1, 0),
                usize::MAX,
            )
            .unwrap()
            .is_empty()
    );
    // The bit stays.
    assert!(v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));
    clean(&mut v);

    let mut v = remount(v);
    assert!(v.store.committed.incompat.has(ENCRYPTION_FEATURE.bit));
    clean(&mut v);
}

#[test]
fn encrypted_subvolume_operations_return_locked_when_locked() {
    let mut v = vol(4096, 1024);
    let master = test_master(0x44);
    let id = v
        .crypt_create(
            b"locked",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();

    assert_eq!(v.select_subvol(id), Err(NxfsError::Locked));
    assert_eq!(v.set_default_subvol(id), Err(NxfsError::NotSupported));
    assert_eq!(v.root_in(id), Err(NxfsError::Locked));
    let fake_ref = InodeRef {
        ino: ROOT_INO,
        generation: 1,
    };
    assert_eq!(v.lookup_in(id, fake_ref, b"a"), Err(NxfsError::Locked));
    assert_eq!(v.getattr_in(id, fake_ref), Err(NxfsError::Locked));
    assert_eq!(v.readdir_in(id, fake_ref, 0, 10), Err(NxfsError::Locked));
    let mut buf = [0u8; 16];
    assert_eq!(
        v.read_at_in(id, fake_ref, 0, &mut buf),
        Err(NxfsError::Locked)
    );
    assert_eq!(v.readlink_in(id, fake_ref), Err(NxfsError::Locked));

    // Even if the low-level store selection is forced, snapshot refuses.
    v.store.select_subvol(id).unwrap();
    assert_eq!(v.snapshot(b"snap", true), Err(NxfsError::NotSupported));
    v.store.select_subvol(FIRST_SUBVOL).unwrap();

    // Plain subvolume continues to work normally.
    let root = v.root().unwrap();
    let f = v.create(root, b"plain.txt", 0o644).unwrap();
    v.write_at(f, 0, b"still plain").unwrap();
    let mut out = [0u8; 11];
    assert_eq!(v.read_at(f, 0, &mut out).unwrap(), 11);
    assert_eq!(&out, b"still plain");
    clean(&mut v);

    // A volume whose default subvolume is encrypted is mounted, with none selected.
    v.store.begin().unwrap();
    v.store
        .insert(
            ROOT_TREE,
            Key::new(0, T_DEFAULT_SUBVOL, 0),
            &id.to_le_bytes(),
        )
        .unwrap();
    v.store.commit((2000, 0)).unwrap();
    let dev = v.into_dev();
    let mut v = Volume::mount(dev, false, (3000, 0)).unwrap();
    assert!(!v.is_any_selected());
    assert_eq!(v.root().map(|_| ()), Err(NxfsError::NoDefaultSubvolume));
    v.select_subvol(FIRST_SUBVOL).unwrap();
    assert!(v.root().is_ok());
}

#[test]
fn fsck_detects_damaged_and_inconsistent_crypt_roots() {
    // 1. A header of a later version.
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c1",
                &test_master(1),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        let mut raw = get_crypt(&mut v, id, 0);
        raw[0] = 2;
        put_crypt(&mut v, id, 0, Some(&raw));
        problem(&mut v, "not known to this version");
        assert_eq!(
            v.crypt_unlock_check(id, &derive_keyfile_slot_key(&[1u8; 64]).unwrap())
                .unwrap_err(),
            NxfsError::NotSupported
        );
    }

    // 2. Missing T_CRYPT_ROOT header (slot items without header).
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c2",
                &test_master(2),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        v.store.begin().unwrap();
        v.store
            .delete(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 0))
            .unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(
            r.problems
                .iter()
                .any(|p| p.contains("without T_CRYPT_ROOT header")),
            "{:?}",
            r.problems
        );
    }

    // 2b. Header without any slot items.
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c2b",
                &test_master(22),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        v.store.begin().unwrap();
        v.store
            .delete(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 1))
            .unwrap();
        v.store
            .delete(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 2))
            .unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(
            r.problems
                .iter()
                .any(|p| p.contains("without any slot items")),
            "{:?}",
            r.problems
        );
    }

    // 2c. SUBVOL_F_ENCRYPTED with no T_CRYPT_ROOT items at all.
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c2c",
                &test_master(23),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        v.store.begin().unwrap();
        for off in 0..=2u64 {
            v.store
                .delete(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, off))
                .unwrap();
        }
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(
            r.problems
                .iter()
                .any(|p| p.contains("SUBVOL_F_ENCRYPTED set without T_CRYPT_ROOT")),
            "{:?}",
            r.problems
        );
    }

    // 3. Orphan T_CRYPT_ROOT header for a non-existent subvolume.
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c3",
                &test_master(3),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        let raw = v
            .store
            .get(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 0))
            .unwrap()
            .unwrap();
        v.store.begin().unwrap();
        v.store
            .insert(ROOT_TREE, Key::new(999, T_CRYPT_ROOT, 0), &raw)
            .unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok(), "orphan T_CRYPT_ROOT must fail fsck");
    }

    // 4. T_CRYPT_ROOT attached to a plain subvolume (no SUBVOL_F_ENCRYPTED).
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c4",
                &test_master(4),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        let raw = v
            .store
            .get(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 0))
            .unwrap()
            .unwrap();
        v.store.begin().unwrap();
        v.store
            .insert(ROOT_TREE, Key::new(FIRST_SUBVOL, T_CRYPT_ROOT, 0), &raw)
            .unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok(), "T_CRYPT_ROOT on plain subvol must fail fsck");
    }

    // 5. Fewer than 2 slots (single recovery slot).
    {
        let mut v = vol(4096, 1024);
        let master = test_master(5);
        let id = v
            .crypt_create(
                b"c5",
                &master,
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        v.store.begin().unwrap();
        v.store
            .delete(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 1))
            .unwrap();
        v.store.commit((2000, 0)).unwrap();
        let r = v.check();
        assert!(!r.ok(), "crypt root with < 2 slots must fail fsck");
    }

    // 6. No recovery key, two of them, and only that: each is reported, and
    // none is a reason to lock somebody out.
    {
        let mut v = vol(4096, 1024);
        let master = test_master(6);
        let id = v
            .crypt_create(
                b"c6",
                &master,
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        let uuid = v.store.label.volume_uuid;
        let recovery = get_crypt(&mut v, id, 2);
        let slot = |i, spec: NewSlot| wrap_slot(&uuid, id, &hdr(), i, &spec, &master).unwrap();
        let key = derive_keyfile_slot_key(&[1u8; 64]).unwrap();

        put_crypt(&mut v, id, 2, Some(&slot(1, test_keyfile_slot(3))));
        problem(&mut v, "0 recovery keys");
        assert_eq!(v.crypt_list_slots(id).unwrap().len(), 2);
        let u = v.crypt_unlock_check(id, &key).unwrap();
        v.crypt_unlock_with(&u).unwrap();

        put_crypt(&mut v, id, 2, Some(&recovery));
        put_crypt(&mut v, id, 3, Some(&slot(2, test_recovery_slot(9))));
        problem(&mut v, "2 recovery keys");
        assert_eq!(v.crypt_list_slots(id).unwrap().len(), 3);
        v.crypt_unlock_check(id, &key).unwrap();

        put_crypt(&mut v, id, 3, None);
        put_crypt(&mut v, id, 1, None);
        problem(&mut v, "no key slot but that of the recovery key");
        let rec = derive_recovery_slot_key(&[2u8; KEY_LEN]).unwrap();
        v.crypt_unlock_check(id, &rec).unwrap();
    }

    // 6b. An item behind the last slot is no slot.
    {
        let mut v = vol(4096, 1024);
        let slots: Vec<NewSlot> = (0..7u8)
            .map(test_keyfile_slot)
            .chain(core::iter::once(test_recovery_slot(99)))
            .collect();
        let id = v.crypt_create(b"c6b", &test_master(63), &slots).unwrap();
        clean(&mut v);
        let slot0 = get_crypt(&mut v, id, 1);
        put_crypt(&mut v, id, 9, Some(&slot0));
        problem(&mut v, "offset 9");
        assert_eq!(v.crypt_list_slots(id).unwrap().len(), MAX_SLOTS);
    }

    // 6c. A slot at another offset than its index says.
    {
        let mut v = vol(4096, 1024);
        let id = v
            .crypt_create(
                b"c6c",
                &test_master(64),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        let slot0 = get_crypt(&mut v, id, 1);
        put_crypt(&mut v, id, 2, Some(&slot0));
        problem(&mut v, "key slot: index");
        assert!(v.crypt_list_slots(id).unwrap()[1].damaged);
    }

    // 7. Crypt root present without the bit of the feature in the slot.
    {
        let mut v = vol(4096, 1024);
        let _id = v
            .crypt_create(
                b"c7",
                &test_master(7),
                &[test_keyfile_slot(1), test_recovery_slot(2)],
            )
            .unwrap();
        v.store.committed.incompat.remove(ENCRYPTION_FEATURE.bit);
        let r = v.check();
        assert!(!r.ok(), "crypt root without the feature must fail fsck");
    }
}

/// A token from another volume (even for the same root id and the same
/// master key) cannot change slots here.
#[test]
fn unlock_token_is_bound_to_its_volume() {
    let master = test_master(0x31);
    let mut a = vol(4096, 1024);
    let id = a
        .crypt_create(
            b"data",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();
    let mut b = Volume::format_with(
        MemoryDisk::new(4096),
        [0xc3u8; 16],
        [0x6bu8; 16],
        (1000, 0),
        1024,
    )
    .unwrap();
    let id_b = b
        .crypt_create(
            b"data",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();
    assert_eq!(id, id_b);
    let tok_b = b
        .crypt_unlock_check(id_b, &derive_keyfile_slot_key(&[1u8; 64]).unwrap())
        .unwrap();
    assert_eq!(
        a.crypt_add_slot(&tok_b, &test_keyfile_slot(3)),
        Err(NxfsError::Invalid)
    );
    assert_eq!(a.crypt_remove_slot(&tok_b, 0), Err(NxfsError::Invalid));
    assert_eq!(a.crypt_list_slots(id).unwrap().len(), 2);
}

/// Header bytes are authenticated, Argon2 parameters have limits, a token dies
/// when its slot is replaced, and fsck flags an encrypted default subvolume.
#[test]
fn e1_review_hardening() {
    let master = test_master(0x44);
    let mut v = vol(4096, 1024);
    let id = v
        .crypt_create(
            b"h",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();
    let kf = derive_keyfile_slot_key(&[1u8; 64]).unwrap();
    let rec = derive_recovery_slot_key(&[2u8; KEY_LEN]).unwrap();
    let orig_slot0 = get_crypt(&mut v, id, 1);

    // 1. A changed byte of the header breaks every slot.
    put_crypt(&mut v, id, 0, Some(&[1, 1, 1, 0, 0, 0, 0, 0]));
    for key in [&kf, &rec] {
        let e = v.crypt_unlock_check(id, key).unwrap_err();
        assert_eq!(e, NxfsError::BadKey);
    }
    // An unknown cipher is another matter.
    put_crypt(&mut v, id, 0, Some(&[1, 2, 0, 0, 0, 0, 0, 0]));
    let e = v.crypt_unlock_check(id, &kf).unwrap_err();
    assert_eq!(e, NxfsError::NotSupported);
    assert_eq!(v.crypt_cipher(id), Ok(2));
    assert!(v.check().notes.iter().any(|n| n.contains("cipher")));
    put_crypt(&mut v, id, 0, Some(hdr().raw()));
    let tok = v.crypt_unlock_check(id, &kf).unwrap();

    // 2. Argon2 parameters outside the limits make no slot and open none.
    for (m, t, l) in [
        (MAX_ARGON2_M_COST_KIB + 1, 3, 1),
        (65_536, MAX_ARGON2_T_COST + 1, 1),
        (65_536, 3, 17),
        (65_536, 0, 1),
        (65_536, 3, 0),
        (15, 3, 2),
    ] {
        let p = Argon2Params {
            m_cost_kib: m,
            t_cost: t,
            lanes: l,
            salt: [7u8; SALT_LEN],
        };
        assert!(!p.is_valid());
        let mut spec = test_passphrase_slot(5);
        spec.kdf = KdfParams::Argon2id(p);
        let uuid = v.store.label.volume_uuid;
        let made = wrap_slot(&uuid, id, &hdr(), 2, &spec, &master);
        assert_eq!(made, Err(NxfsError::Invalid));
        assert_eq!(v.crypt_add_slot(&tok, &spec), Err(NxfsError::Invalid));
    }

    // 3. A token stops working once its slot's bytes change (same index).
    let uuid = v.store.label.volume_uuid;
    let replaced = wrap_slot(&uuid, id, &hdr(), 0, &test_keyfile_slot(9), &master).unwrap();
    put_crypt(&mut v, id, 1, Some(&replaced));
    assert_eq!(
        v.crypt_add_slot(&tok, &test_keyfile_slot(3)),
        Err(NxfsError::Invalid)
    );
    assert_eq!(v.crypt_remove_slot(&tok, 0), Err(NxfsError::Invalid));
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id, T_CRYPT_ROOT, 1), &orig_slot0)
        .unwrap();
    v.store.commit((3000, 0)).unwrap();
    v.crypt_add_slot(&tok, &test_keyfile_slot(3)).unwrap();
    clean(&mut v);

    // 4. fsck flags an encrypted default subvolume.
    v.store.begin().unwrap();
    v.store
        .insert(
            ROOT_TREE,
            Key::new(0, T_DEFAULT_SUBVOL, 0),
            &id.to_le_bytes(),
        )
        .unwrap();
    v.store.commit((3001, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems.iter().any(|p| p.contains("default subvolume")),
        "{:?}",
        r.problems
    );
}

#[test]
fn split_items_roundtrip_and_single_item_slot_updates() {
    let mut v = vol(4096, 1024);
    let master = test_master(0x51);
    let pp_spec = test_passphrase_slot(11);
    let pp_key = SlotKey::from_bytes(SlotType::Passphrase, pp_spec.slot_key.as_bytes()).unwrap();
    let kf_spec = test_keyfile_slot(22);
    let kf_key = derive_keyfile_slot_key(&[22u8; 64]).unwrap();
    let rec_spec = test_recovery_slot(33);
    let rec_key = derive_recovery_slot_key(&[33u8; KEY_LEN]).unwrap();

    let id = v
        .crypt_create(b"split", &master, &[pp_spec, kf_spec, rec_spec])
        .unwrap();

    // Round-trip unlock with passphrase-derived key, key file, and recovery.
    let u_pp = v.crypt_unlock_check(id, &pp_key).unwrap();
    assert_eq!(u_pp.slot_index(), 0);
    assert_eq!(u_pp.master().as_bytes(), master.as_bytes());
    let u_kf = v.crypt_unlock_check(id, &kf_key).unwrap();
    assert_eq!(u_kf.slot_index(), 1);
    assert_eq!(u_kf.master().as_bytes(), master.as_bytes());
    let u_rec = v.crypt_unlock_check(id, &rec_key).unwrap();
    assert_eq!(u_rec.slot_index(), 2);
    assert_eq!(u_rec.master().as_bytes(), master.as_bytes());

    let crypt_items = |v: &mut Volume<MemoryDisk>| {
        v.store
            .range(
                ROOT_TREE,
                Key::new(id, T_CRYPT_ROOT, 0),
                Key::new(id, T_CRYPT_ROOT + 1, 0),
                usize::MAX,
            )
            .unwrap()
    };

    // Initial layout: header at offset 0 (8 B) + slots at offsets 1, 2, 3.
    let before = crypt_items(&mut v);
    let keys_before: Vec<u64> = before.iter().map(|(k, _)| k.offset).collect();
    assert_eq!(keys_before, vec![0, 1, 2, 3]);
    assert_eq!(before[0].1, hdr().raw());
    assert_eq!(before[1].1.len(), 148); // passphrase
    assert_eq!(before[2].1.len(), 104); // keyfile
    assert_eq!(before[3].1.len(), 104); // recovery

    // add-slot writes exactly one new item (offset 4); header and slots 0..=2 untouched.
    let added = v.crypt_add_slot(&u_rec, &test_keyfile_slot(44)).unwrap();
    assert_eq!(added, 3);
    let after_add = crypt_items(&mut v);
    let keys_after_add: Vec<u64> = after_add.iter().map(|(k, _)| k.offset).collect();
    assert_eq!(keys_after_add, vec![0, 1, 2, 3, 4]);
    assert_eq!(after_add[..4], before[..]);

    // remove-slot deletes exactly one item (offset 2 -> slot index 1); header and rest untouched.
    v.crypt_remove_slot(&u_rec, 1).unwrap();
    let after_rem = crypt_items(&mut v);
    let keys_after_rem: Vec<u64> = after_rem.iter().map(|(k, _)| k.offset).collect();
    assert_eq!(keys_after_rem, vec![0, 1, 3, 4]);
    assert_eq!(after_rem[0], before[0]); // header untouched
    assert_eq!(after_rem[1], before[1]); // slot 0 untouched
    assert_eq!(after_rem[2], before[3]); // slot 2 (recovery) untouched
    assert_eq!(after_rem[3], after_add[4]); // slot 3 untouched
    clean(&mut v);
}

#[test]
fn key_commitment_flip_and_different_master_rejection() {
    let mut v = vol(4096, 1024);
    let master = test_master(0x61);
    let kf_key = derive_keyfile_slot_key(&[1u8; 64]).unwrap();
    let rec_key = derive_recovery_slot_key(&[2u8; KEY_LEN]).unwrap();
    let id = v
        .crypt_create(
            b"commit",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();

    // 1. Flipping one byte of the stored commitment on every slot makes every slot fail.
    let orig_s1 = v
        .store
        .get(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 1))
        .unwrap()
        .unwrap();
    let orig_s2 = v
        .store
        .get(ROOT_TREE, &Key::new(id, T_CRYPT_ROOT, 2))
        .unwrap()
        .unwrap();
    let mut bad_s1 = orig_s1.clone();
    let mut bad_s2 = orig_s2.clone();
    bad_s1[103] ^= 0x01;
    bad_s2[103] ^= 0x01;
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id, T_CRYPT_ROOT, 1), &bad_s1)
        .unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id, T_CRYPT_ROOT, 2), &bad_s2)
        .unwrap();
    v.store.commit((2000, 0)).unwrap();
    assert_eq!(
        v.crypt_unlock_check(id, &kf_key).unwrap_err(),
        NxfsError::BadKey
    );
    assert_eq!(
        v.crypt_unlock_check(id, &rec_key).unwrap_err(),
        NxfsError::BadKey
    );

    // 2. Disagreeing commitments across two slots fails fsck. Adding a slot
    //    stays possible, and then the damaged one can go.
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id, T_CRYPT_ROOT, 2), &orig_s2)
        .unwrap();
    v.store.commit((2001, 0)).unwrap();
    let r = v.check();
    assert!(
        r.problems
            .iter()
            .any(|p| p.contains("not of the same master key")),
        "{:?}",
        r.problems
    );
    let u_rec = v.crypt_unlock_check(id, &rec_key).unwrap();
    assert_eq!(v.crypt_add_slot(&u_rec, &test_keyfile_slot(9)), Ok(2));
    // (The new one is the only good one that is not the recovery key.)
    assert_eq!(v.crypt_remove_slot(&u_rec, 2), Err(NxfsError::Invalid));
    v.crypt_remove_slot(&u_rec, 0).unwrap();
    clean(&mut v);
    assert_eq!(v.crypt_add_slot(&u_rec, &test_keyfile_slot(1)), Ok(0));
    v.crypt_remove_slot(&u_rec, 2).unwrap();

    // Restore clean slot 0.
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id, T_CRYPT_ROOT, 1), &orig_s1)
        .unwrap();
    v.store.commit((2002, 0)).unwrap();
    clean(&mut v);

    // 3. Build a slot by hand whose wrapped key legitimately decrypts (valid AEAD
    //    tag over valid AAD) to a DIFFERENT master key than the stored commitment:
    //    must be rejected by the commitment check with BadKey.
    let uuid = v.store.label.volume_uuid;
    let fake_master = test_master(0xee);
    let spec = test_keyfile_slot(77);
    let spec_key = derive_keyfile_slot_key(&[77u8; 64]).unwrap();
    let mut forged = wrap_slot(&uuid, id, &hdr(), 0, &spec, &master).unwrap();
    let head = hdr();
    let aad = slot_aad(
        &uuid,
        id,
        &CryptHeaderRef::parse(head.raw()).unwrap(),
        &KeySlotRef::over(&forged).unwrap(),
    )
    .unwrap();
    let mut wrapped_key = *fake_master.as_bytes();
    let tag = aes_256_gcm_siv_encrypt_detached(
        spec.slot_key.as_bytes(),
        &spec.nonce,
        &aad,
        &mut wrapped_key,
    )
    .unwrap();
    // Sanity: raw AEAD decrypt succeeds and yields fake_master.
    let mut check_pt = wrapped_key;
    aes_256_gcm_siv_decrypt_detached(
        spec.slot_key.as_bytes(),
        &spec.nonce,
        &aad,
        &mut check_pt,
        &tag,
    )
    .unwrap();
    assert_eq!(&check_pt, fake_master.as_bytes());

    KeySlotMut::over(&mut forged)
        .unwrap()
        .set_wrapped_key(wrapped_key)
        .set_tag(tag);
    assert_eq!(
        unwrap_raw(&uuid, id, &hdr(), (0, &forged), &spec_key).unwrap_err(),
        NxfsError::BadKey
    );

    // Also verify through Volume::crypt_unlock_check on disk.
    put_crypt(&mut v, id, 1, Some(&forged));
    assert_eq!(
        v.crypt_unlock_check(id, &spec_key).unwrap_err(),
        NxfsError::BadKey
    );
}

#[test]
fn slot_aad_rejects_swapped_offsets_and_moved_root_id() {
    let mut v = vol(4096, 1024);
    let master = test_master(0x88);
    let k1 = derive_keyfile_slot_key(&[1u8; 64]).unwrap();
    let k2 = derive_keyfile_slot_key(&[2u8; 64]).unwrap();
    let rec = derive_recovery_slot_key(&[3u8; KEY_LEN]).unwrap();
    let id1 = v
        .crypt_create(
            b"r1",
            &master,
            &[
                test_keyfile_slot(1),
                test_keyfile_slot(2),
                test_recovery_slot(3),
            ],
        )
        .unwrap();
    let id2 = v
        .crypt_create(
            b"r2",
            &master,
            &[test_keyfile_slot(10), test_recovery_slot(20)],
        )
        .unwrap();

    let s0_raw = v
        .store
        .get(ROOT_TREE, &Key::new(id1, T_CRYPT_ROOT, 1))
        .unwrap()
        .unwrap();
    let s1_raw = v
        .store
        .get(ROOT_TREE, &Key::new(id1, T_CRYPT_ROOT, 2))
        .unwrap()
        .unwrap();

    // 1. Raw swap of offsets 1 and 2 -> both slots are damaged (index != offset - 1);
    //    the third one still opens.
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id1, T_CRYPT_ROOT, 1), &s1_raw)
        .unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id1, T_CRYPT_ROOT, 2), &s0_raw)
        .unwrap();
    v.store.commit((2000, 0)).unwrap();
    assert_eq!(
        v.crypt_unlock_check(id1, &k1).unwrap_err(),
        NxfsError::BadKey
    );
    assert_eq!(
        v.crypt_unlock_check(id1, &k2).unwrap_err(),
        NxfsError::BadKey
    );
    assert!(v.crypt_unlock_check(id1, &rec).is_ok());

    // 2. Even if an attacker patches the stored `index` byte to match the swapped
    //    offsets, AAD binds `index` so both slots fail with BadKey.
    let mut patched_s1 = s1_raw.clone();
    patched_s1[1] = 0; // index 0 at offset 1
    let mut patched_s0 = s0_raw.clone();
    patched_s0[1] = 1; // index 1 at offset 2
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id1, T_CRYPT_ROOT, 1), &patched_s1)
        .unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id1, T_CRYPT_ROOT, 2), &patched_s0)
        .unwrap();
    v.store.commit((2001, 0)).unwrap();
    assert_eq!(
        v.crypt_unlock_check(id1, &k1).unwrap_err(),
        NxfsError::BadKey
    );
    assert_eq!(
        v.crypt_unlock_check(id1, &k2).unwrap_err(),
        NxfsError::BadKey
    );
    // Recovery slot at offset 3 still works.
    assert!(v.crypt_unlock_check(id1, &rec).is_ok());

    // 3. Moving slot 0 of root id1 to root id2 (same offset 1, same index 0,
    //    same volume uuid, same master) fails to unlock id2 with BadKey because
    //    AAD binds root_id.
    v.store.begin().unwrap();
    v.store
        .insert(ROOT_TREE, Key::new(id2, T_CRYPT_ROOT, 1), &s0_raw)
        .unwrap();
    v.store.commit((2002, 0)).unwrap();
    assert_eq!(
        v.crypt_unlock_check(id2, &k1).unwrap_err(),
        NxfsError::BadKey
    );
}

/// A slot of a type that a later version makes (here as large as one with TPM
/// and PIN) is passed over, kept, listed, and can be removed.
#[test]
fn slots_of_unknown_types_and_damaged_ones() {
    let mut v = vol(4096, 1024);
    let master = test_master(0xaa);
    let id = v
        .crypt_create(
            b"tpm",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
        )
        .unwrap();
    let mut unknown = get_crypt(&mut v, id, 1);
    unknown[1] = 2;
    unknown[2] = 4;
    unknown.resize(104 + 726, 0x5a);
    KeySlotMut::over(&mut unknown).unwrap().set_params_len(726);
    put_crypt(&mut v, id, 3, Some(&unknown));
    // One of a later version may be of any length and content.
    put_crypt(&mut v, id, 4, Some(&[2, 77, 1, 9]));
    let r = v.check();
    assert!(r.ok(), "{:?}", r.problems);
    let notes = r.notes.iter().filter(|n| n.contains("does not know key"));
    assert_eq!(notes.count(), 2, "{:?}", r.notes);

    let mut v = remount(v);
    let list = v.crypt_list_slots(id).unwrap();
    let told: Vec<_> = list.iter().map(|s| (s.slot_type, s.damaged)).collect();
    assert_eq!(
        told,
        [
            (Some(SlotType::KeyFile), false),
            (Some(SlotType::Recovery), false),
            (None, false),
            (None, false)
        ]
    );
    let rec = derive_recovery_slot_key(&[2u8; KEY_LEN]).unwrap();
    let u = v.crypt_unlock_check(id, &rec).unwrap();
    // Their places are taken.
    assert_eq!(v.crypt_add_slot(&u, &test_keyfile_slot(7)), Ok(4));
    v.crypt_remove_slot(&u, 4).unwrap();
    assert_eq!(get_crypt(&mut v, id, 3), unknown);
    // Each counts as one that is not the recovery key.
    v.crypt_remove_slot(&u, 0).unwrap();
    v.crypt_remove_slot(&u, 3).unwrap();
    assert_eq!(v.crypt_remove_slot(&u, 2), Err(NxfsError::Invalid));

    // A damaged one does not count, takes its place, and can go.
    put_crypt(&mut v, id, 1, Some(&[1, 0, 2]));
    problem(&mut v, "key slot at offset 1");
    assert!(v.crypt_list_slots(id).unwrap()[0].damaged);
    let u = v.crypt_unlock_check(id, &rec).unwrap();
    assert_eq!(v.crypt_remove_slot(&u, 2), Err(NxfsError::Invalid));
    assert_eq!(v.crypt_add_slot(&u, &test_keyfile_slot(7)), Ok(3));
    v.crypt_remove_slot(&u, 0).unwrap();
    v.crypt_remove_slot(&u, 2).unwrap();
    clean(&mut v);
    let key = derive_keyfile_slot_key(&[7u8; 64]).unwrap();
    v.crypt_unlock(id, &key).unwrap();
}

/// A passphrase slot with parameters outside the limits opens nothing: it is
/// damaged, and not the one that is left when the last good one goes.
#[test]
fn a_slot_with_wrong_argon2_parameters_is_damaged() {
    let mut v = vol(4096, 1024);
    let master = test_master(0xac);
    let slots = [
        test_passphrase_slot(1),
        test_recovery_slot(2),
        test_keyfile_slot(3),
    ];
    let id = v.crypt_create(b"argon", &master, &slots).unwrap();
    let key = derive_keyfile_slot_key(&[3u8; 64]).unwrap();
    let u = v.crypt_unlock_check(id, &key).unwrap();
    let good = get_crypt(&mut v, id, 1);
    // No memory, no passes, 17 lanes.
    for (at, x) in [(104, 0), (108, 0), (112, 17)] {
        let mut raw = good.clone();
        put_u32(&mut raw, at, x);
        put_crypt(&mut v, id, 1, Some(&raw));
        let list = v.crypt_list_slots(id).unwrap();
        assert_eq!(list[0].slot_type, Some(SlotType::Passphrase));
        assert!(list[0].damaged && !list[1].damaged && !list[2].damaged);
        let found = v.check().problems;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("key slot 0: "), "{found:?}");
        assert_eq!(v.crypt_remove_slot(&u, 2), Err(NxfsError::Invalid));
    }
    assert_eq!(v.crypt_add_slot(&u, &test_keyfile_slot(7)), Ok(3));
    v.crypt_remove_slot(&u, 0).unwrap();
    v.crypt_remove_slot(&u, 3).unwrap();
    clean(&mut v);
    put_crypt(&mut v, id, 1, Some(&good));
    v.crypt_remove_slot(&u, 2).unwrap();
    assert!(!v.crypt_list_slots(id).unwrap()[0].damaged);
}

/// Slots that agree with each other can still be wrong: the key tells.
#[test]
fn the_check_compares_the_slots_with_the_master_key() {
    let mut v = vol(4096, 1024);
    let master = test_master(0xae);
    let slots = [test_keyfile_slot(1), test_recovery_slot(2)];
    let id = v.crypt_create(b"both", &master, &slots).unwrap();
    v.crypt_unlock(id, &derive_keyfile_slot_key(&[1u8; 64]).unwrap())
        .unwrap();
    clean(&mut v);
    for at in [1, 2] {
        let mut raw = get_crypt(&mut v, id, at);
        raw[80] ^= 1;
        put_crypt(&mut v, id, at, Some(&raw));
    }
    let found = v.check().problems;
    assert_eq!(found.len(), 2, "{found:?}");
    for (slot, p) in found.iter().enumerate() {
        assert!(p.contains(&format!("key slot {slot} is not of its master key")));
    }
    v.crypt_lock(id).unwrap();
    clean(&mut v);
}

/// Nobody can make a new recovery slot: what may be the only one stays,
/// however damaged it is.
#[test]
fn a_damaged_recovery_slot_is_not_removed() {
    let mut v = vol(4096, 1024);
    let master = test_master(0xad);
    let slots = [
        test_keyfile_slot(1),
        test_recovery_slot(2),
        test_keyfile_slot(3),
    ];
    let id = v.crypt_create(b"rec", &master, &slots).unwrap();
    let key = derive_keyfile_slot_key(&[1u8; 64]).unwrap();
    let u = v.crypt_unlock_check(id, &key).unwrap();
    let good = get_crypt(&mut v, id, 2);
    let no = Err(NxfsError::Invalid);
    let damaged = |at: usize, x: u8| {
        let mut raw = good.clone();
        raw[at] = x;
        raw
    };
    let commitment = damaged(80, !good[80]);
    // Its index, its type, its length, its commitment.
    for raw in [
        damaged(1, 5),
        damaged(2, 0),
        damaged(2, 1),
        good[..103].to_vec(),
        vec![],
        commitment.clone(),
    ] {
        put_crypt(&mut v, id, 2, Some(&raw));
        assert_eq!(v.crypt_remove_slot(&u, 1), no, "{raw:?}");
        assert_eq!(get_crypt(&mut v, id, 2), raw);
    }
    // Another damaged one can go beside it, which is not of its type.
    put_crypt(&mut v, id, 3, Some(&[1, 2, 2]));
    v.crypt_remove_slot(&u, 2).unwrap();
    // But not if it may be the recovery slot itself.
    assert_eq!(v.crypt_add_slot(&u, &test_keyfile_slot(3)), Ok(2));
    put_crypt(&mut v, id, 2, Some(&[1, 1, 0]));
    put_crypt(&mut v, id, 3, Some(&[1, 2, 2]));
    assert_eq!(v.crypt_remove_slot(&u, 1), no);
    assert_eq!(v.crypt_remove_slot(&u, 2), no);
    // With a good recovery slot everything that is damaged can go.
    put_crypt(&mut v, id, 2, Some(&good));
    v.crypt_remove_slot(&u, 2).unwrap();
    assert_eq!(v.crypt_remove_slot(&u, 1), no);
    put_crypt(&mut v, id, 4, Some(&commitment));
    let mut raw = commitment;
    raw[1] = 3;
    put_crypt(&mut v, id, 4, Some(&raw));
    v.crypt_remove_slot(&u, 3).unwrap();
    clean(&mut v);
}

/// Unlocking again that fails changes nothing: the files that are open stay so,
/// and the open batch goes on.
#[test]
fn a_failed_unlock_leaves_the_session_as_it_was() {
    let mut v = vol(4096, 1024);
    let at = Key::new(0, T_CRYPT_META, 0);
    let make = |v: &mut Volume<MemoryDisk>, seed: u8| {
        let slots = [test_keyfile_slot(seed), test_recovery_slot(seed + 1)];
        let id = v
            .crypt_create(&[b'a' + seed], &test_master(seed), &slots)
            .unwrap();
        let key = derive_keyfile_slot_key(&[seed; 64]).unwrap();
        v.crypt_unlock(id, &key).unwrap();
        v.select_subvol(id).unwrap();
        let root = v.root().unwrap();
        let f = v.create(root, b"file", 0o644).unwrap();
        v.select_subvol(FIRST_SUBVOL).unwrap();
        // `CRYPT_META` of a later version.
        let mut raw = v.store.get(id, &at).unwrap().unwrap();
        raw[0] = 2;
        v.store.begin().unwrap();
        v.store.insert(id, at, &raw).unwrap();
        v.store.commit((2000, 0)).unwrap();
        (id, key, f)
    };
    let (first, first_key, f) = make(&mut v, 1);
    let (second, second_key, _) = make(&mut v, 11);
    v.crypt_lock(second).unwrap();
    v.select_subvol(first).unwrap();
    v.set_durability(Durability::Batched {
        max_dirty_nodes: 1000,
    })
    .unwrap();
    v.open(f).unwrap();
    v.setattr(f, Some(0o600), None, None, None, None).unwrap();
    let generation = v.store.generation();
    let later = Err(NxfsError::NotSupported);
    for (id, key) in [(first, &first_key), (second, &second_key)] {
        assert_eq!(v.crypt_unlock(id, key), later);
        assert_eq!(v.crypt_is_unlocked(id), id == first);
        assert!(v.store.in_txn());
        assert_eq!(v.store.generation(), generation);
        assert_eq!(v.getattr(f).unwrap().mode & 0o777, 0o600);
    }
    v.release(f).unwrap();
    v.sync().unwrap();
    assert_eq!(v.getattr(f).unwrap().mode & 0o777, 0o600);
}

/// What `CRYPT_META` says decides at unlocking: about LZ4, and whether this
/// version may use the subvolume at all.
#[test]
fn unlocking_reads_crypt_meta() {
    let mut v = vol_features(4096, 1024, WITH_LZ4);
    let master = test_master(0xbb);
    let id = v
        .crypt_create_with(
            b"meta",
            &master,
            &[test_keyfile_slot(1), test_recovery_slot(2)],
            CRYPT_FLAG_LZ4,
            (0, 0),
        )
        .unwrap();
    let key = derive_keyfile_slot_key(&[1u8; 64]).unwrap();
    v.crypt_unlock(id, &key).unwrap();
    v.select_subvol(id).unwrap();
    let root = v.root().unwrap();
    let f = v.create(root, b"file", 0o644).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();
    let at = Key::new(0, T_CRYPT_META, 0);
    let good = v.store.get(id, &at).unwrap().unwrap();
    let put = |v: &mut Volume<MemoryDisk>, raw: Option<&[u8]>| {
        v.store.begin().unwrap();
        match raw {
            Some(raw) => v.store.insert(id, at, raw).unwrap(),
            None => assert!(v.store.delete(id, &at).unwrap()),
        };
        v.store.commit((2000, 0)).unwrap();
        v.crypt_lock(id).unwrap();
        v.crypt_unlock(id, &key)
    };

    // Unknown flags stay and do no harm.
    let mut raw = good.clone();
    put_u32(&mut raw, 4, 0x8000_0002);
    put(&mut v, Some(&raw)).unwrap();
    assert_eq!(v.crypt_root_flags(id), Ok(Some(0x8000_0002)));
    v.select_subvol(id).unwrap();
    assert_eq!(v.set_compression(f, true), Err(NxfsError::NotSupported));
    v.select_subvol(FIRST_SUBVOL).unwrap();
    put(&mut v, Some(&good)).unwrap();
    v.select_subvol(id).unwrap();
    v.set_compression(f, true).unwrap();
    v.select_subvol(FIRST_SUBVOL).unwrap();

    // Without the item the files can still be read.
    put(&mut v, None).unwrap();
    assert_eq!(v.crypt_root_flags(id), Err(NxfsError::Corrupted));
    assert!(
        v.lookup_in(id, root, b"none")
            .is_err_and(|e| e == NxfsError::NotFound)
    );
    assert!(!v.check().ok());

    // A later version of the item: it stays locked.
    let mut raw = good.clone();
    raw[0] = 2;
    assert_eq!(put(&mut v, Some(&raw)), Err(NxfsError::NotSupported));
    assert!(!v.crypt_is_unlocked(id));
}

/// What the kernel says about the memory at `p`: locked, or not.
#[cfg(all(target_os = "linux", feature = "cli"))]
fn is_locked(p: *const u8) -> bool {
    let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let mut here = false;
    for line in maps.lines() {
        let range = line.split(' ').next().unwrap().split_once('-');
        let number = |s| usize::from_str_radix(s, 16);
        if let Some((from, to)) = range
            && let (Ok(from), Ok(to)) = (number(from), number(to))
        {
            here = (from..to).contains(&p.addr());
        } else if here && let Some(flags) = line.strip_prefix("VmFlags:") {
            return flags.split(' ').any(|f| f == "lo");
        }
    }
    false
}

#[test]
#[cfg(all(target_os = "linux", feature = "cli"))]
fn the_pages_of_session_keys_are_locked() {
    let page = vec![0u8; 8192];
    // SAFETY: the range is in a live buffer.
    if unsafe { libc::mlock(page.as_ptr().cast(), 1) } != 0 {
        return; // not allowed here
    }
    if !is_locked(page.as_ptr()) {
        return; // QEMU's user mode never shows a page as locked
    }
    let mut v = vol(4096, 1024);
    let slots = [test_keyfile_slot(1), test_recovery_slot(2)];
    let id = v.crypt_create(b"lock", &test_master(0xaf), &slots).unwrap();
    v.crypt_unlock(id, &derive_keyfile_slot_key(&[1u8; 64]).unwrap())
        .unwrap();
    v.store.with_test_keys(id, |keys| {
        assert!(is_locked(keys.node.as_bytes().as_ptr()));
        assert!(is_locked(keys.data.as_bytes().as_ptr()));
        assert!(is_locked(keys.dirhash.as_bytes().as_ptr()));
    });
}
