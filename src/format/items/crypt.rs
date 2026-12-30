// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Items of encrypted subvolumes (ENCRYPTION 3 and 8): where their fields are.
// Keys and ciphers are not here.

use super::Volume;
use crate::format::fields::layout;
use crate::format::ptr::Ptr40;
use crate::format::registry::NODE_ENCRYPTED;
use crate::format::{FormatError, MAX_ITEM, Result, must};

/// The first version of the header, of a slot and of CRYPT_META, and the only
/// ones.
pub const CRYPT_VERSION: u8 = 1;
pub const CIPHER_AES_256_GCM_SIV: u8 = 1;
/// Key slots of a subvolume; that of index `i` has the offset `i + 1`.
pub const MAX_KEY_SLOTS: u64 = 8;

pub const SLOT_PASSPHRASE: u8 = 1;
pub const SLOT_KEY_FILE: u8 = 2;
pub const SLOT_RECOVERY: u8 = 3;

layout! {
    /// `(subvol, CRYPT_ROOT, 0)`.
    CryptHeaderRef, CryptHeaderMut, CRYPT_HEADER_FIELDS, len 8;
    0 version set_version: u8;
    1 cipher set_cipher: u8;
}

impl<'a> CryptHeaderRef<'a> {
    /// (An unknown cipher is met when unlocking, not here.)
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let h = Self::over(b)?;
        known_version(h.version(), "version of a key header")?;
        must(b.len() <= MAX_ITEM, "key header: length")?;
        Ok(h)
    }
}

layout! {
    /// `(subvol, CRYPT_ROOT, 1 + index)`.
    KeySlotRef, KeySlotMut, KEY_SLOT_FIELDS, len 104;
    0 version set_version: u8;
    1 index set_index: u8;
    2 kind set_kind: u8;
    4 fixed_len set_fixed_len: u16;
    6 params_len set_params_len: u16;
    8 nonce set_nonce: [u8; 12];
    24 wrapped_key set_wrapped_key: [u8; 32];
    56 tag set_tag: [u8; 16];
    72 commitment set_commitment: [u8; 32];
}

impl<'a> KeySlotRef<'a> {
    /// `None`: a slot of an unknown version or type. It is passed over and
    /// kept, and is nothing wrong.
    pub fn parse(offset: u64, b: &'a [u8]) -> Result<Option<Self>> {
        must((1..=MAX_KEY_SLOTS).contains(&offset), "key slot: number")?;
        let [version, _, kind, ..] = *b else {
            return Err(FormatError::Damaged("key slot: too short"));
        };
        must(version != 0, "key slot: version")?;
        must(version != CRYPT_VERSION || kind != 0, "key slot: kind")?;
        if version != CRYPT_VERSION || !(SLOT_PASSPHRASE..=SLOT_RECOVERY).contains(&kind) {
            return Ok(None);
        }
        let s = Self::over(b)?;
        must(u64::from(s.index()) + 1 == offset, "key slot: index")?;
        let fixed = usize::from(s.fixed_len());
        must(
            fixed >= Self::LEN
                && b.len() <= MAX_ITEM
                && fixed + usize::from(s.params_len()) == b.len(),
            "key slot: length",
        )?;
        let params = if kind == SLOT_PASSPHRASE {
            Argon2Params::LEN
        } else {
            0
        };
        must(s.params().len() >= params, "key slot: parameters")?;
        Ok(Some(s))
    }

    pub fn params(&self) -> &'a [u8] {
        self.0.get(self.fixed_len().into()..).unwrap_or(&[])
    }
}

layout! {
    /// Parameters of a passphrase.
    Argon2Params, Argon2ParamsMut, ARGON2_FIELDS, len 44;
    0 memory_kib set_memory_kib: u32;
    4 passes set_passes: u32;
    8 lanes set_lanes: u32;
    12 salt set_salt: [u8; 32];
}

pub(super) fn check_crypt_root(offset: u64, b: &[u8]) -> Result<()> {
    match offset {
        0 => CryptHeaderRef::parse(b).map(|_| ()),
        n => KeySlotRef::parse(n, b).map(|_| ()),
    }
}

layout! {
    /// `(0, CRYPT_META, 0)` in the tree of an encrypted subvolume.
    CryptMetaRef, CryptMetaMut, CRYPT_META_FIELDS, len 64;
    0 version set_version: u8;
    4 flags set_flags: u32;
    8 next_ino set_next_ino: u64;
    16 tags set_tags: Ptr40;
    56 pending_ino set_pending_ino: u64;
}

/// Compress new data.
pub const CRYPT_META_LZ4: u32 = 1;

impl<'a> CryptMetaRef<'a> {
    pub fn parse(vol: &Volume, b: &'a [u8]) -> Result<Self> {
        let m = Self::over(b)?;
        known_version(m.version(), "version of CRYPT_META")?;
        let tags = m.tags().0;
        if !tags.is_none() {
            vol.check_ptr(&tags)?;
            must(tags.kind == NODE_ENCRYPTED, "CRYPT_META: a plain tag tree")?;
        }
        Ok(m)
    }
}

fn known_version(version: u8, what: &'static str) -> Result<()> {
    match version {
        CRYPT_VERSION => Ok(()),
        0 => Err(FormatError::Damaged(what)),
        v => Err(FormatError::Unsupported {
            what,
            number: v.into(),
        }),
    }
}
