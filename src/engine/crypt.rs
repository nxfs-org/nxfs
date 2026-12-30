// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Keys of encrypted subvolumes and their key slots (ENCRYPTION 2 and 3).
//! Where the fields are, and what the cipher is given besides key and text,
//! `format` says; here is what is done with a key.
//!
//! `no_std` + `alloc`, no randomness, no `std`. All key material is held in
//! heap-allocated `Box` buffers that zero themselves on drop (`Zeroize` +
//! `ZeroizeOnDrop`), never `Clone`, and never reveal bytes via `Debug`.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use aes_gcm_siv::{AeadInPlace, Aes256GcmSiv, Key as AeadKey, KeyInit, Nonce, Tag};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
// Pulled in for its `zeroize` feature only (Cargo.toml).
use aes as _;
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::fallible::no_mem;
use super::format::Result;
use crate::error::NxfsError;
use crate::format::items::crypt as on_disk;
use crate::format::items::crypt::{
    CRYPT_META_LZ4, CRYPT_VERSION, CryptHeaderMut, CryptHeaderRef, KeySlotMut, KeySlotRef,
    MAX_KEY_SLOTS, SLOT_KEY_FILE, SLOT_PASSPHRASE, SLOT_RECOVERY,
};
use crate::format::sealed::{
    COMMITMENT, DATA_KEY, KEY_FILE_SLOT_KEY, NAME_KEY, RECOVERY_SLOT_KEY, key_info, slot_aad,
};

pub use crate::format::items::crypt::CIPHER_AES_256_GCM_SIV;

/// Length of master, slot, node and data keys (256 bits).
pub const KEY_LEN: usize = 32;
/// Length of a per-root SipHash-2-4 directory-hash key (128 bits).
pub const DIRHASH_KEY_LEN: usize = 16;
/// Length of an AES-256-GCM-SIV nonce (96 bits).
pub const NONCE_LEN: usize = 12;
/// Length of an AES-256-GCM-SIV authentication tag (128 bits).
pub const TAG_LEN: usize = 16;
/// Length of a per-slot KDF salt (256 bits).
pub const SALT_LEN: usize = 32;
/// Minimum length of a key file (256 bits).
pub const MIN_KEYFILE_LEN: usize = 32;
/// Length of a per-slot HMAC-SHA256 key commitment (256 bits).
pub const KEY_COMMITMENT_LEN: usize = 32;

/// Compress new data of the subvolume (a flag of its `CRYPT_META`).
pub const CRYPT_FLAG_LZ4: u32 = CRYPT_META_LZ4;
/// The flags of `CRYPT_META` that this version knows.
pub const CRYPT_FLAGS_KNOWN: u32 = CRYPT_FLAG_LZ4;
/// A subvolume is made with at least this many slots: the recovery key and
/// another one.
pub const MIN_SLOTS: usize = 2;
pub const MAX_SLOTS: usize = MAX_KEY_SLOTS as usize;

/// Limits of the parameters of a passphrase, checked before they are used: a
/// hostile image cannot make somebody allocate or compute without bound.
const MAX_ARGON2_LANES: u32 = 16;
pub const MAX_ARGON2_M_COST_KIB: u32 = 4096 * 1024;
pub const MAX_ARGON2_T_COST: u32 = 16;

type HmacSha256 = Hmac<Sha256>;

/// Fallibly allocate a zeroed heap buffer of `N` bytes without placing an
/// `[u8; N]` on the stack.
fn try_box_zeroed<const N: usize>() -> Result<Box<[u8; N]>> {
    let mut v = Vec::new();
    v.try_reserve_exact(N).map_err(|_| no_mem())?;
    v.resize(N, 0u8);
    let slice: Box<[u8]> = v.into_boxed_slice();
    lock_pages(&slice);
    slice.try_into().map_err(|_| no_mem())
}

/// Keep the pages of a key, which is still empty, out of the swap (ENCRYPTION
/// 4). They stay locked when the key is dropped: page locks are not counted, and
/// other keys can be in the same page. The tool warns if locking is refused.
#[cfg(all(target_os = "linux", feature = "cli"))]
fn lock_pages(b: &[u8]) {
    // SAFETY: the range is a live allocation; locking does not change it.
    let _ = unsafe { libc::mlock(b.as_ptr().cast(), b.len()) };
}

#[cfg(not(all(target_os = "linux", feature = "cli")))]
fn lock_pages(_: &[u8]) {}

/// Define a heap-backed secret key type: `Zeroize` + `ZeroizeOnDrop`, no
/// `Clone`, redacted `Debug`.
macro_rules! define_key_type {
    ($(#[$meta:meta])* $name:ident, $len:expr) => {
        $(#[$meta])*
        pub struct $name(Box<[u8; $len]>);

        impl $name {
            /// Fallibly allocate a zeroed key buffer on the heap.
            pub fn try_new_zeroed() -> Result<Self> {
                Ok(Self(try_box_zeroed::<$len>()?))
            }

            /// Fallibly copy raw key bytes into a heap buffer.
            pub fn from_bytes(bytes: &[u8; $len]) -> Result<Self> {
                let mut key = Self::try_new_zeroed()?;
                key.0.copy_from_slice(bytes);
                Ok(key)
            }

            /// Fallibly copy a slice into a heap buffer; length must match.
            pub fn from_slice(bytes: &[u8]) -> Result<Self> {
                if bytes.len() != $len {
                    return Err(NxfsError::Invalid);
                }
                let mut key = Self::try_new_zeroed()?;
                key.0.copy_from_slice(bytes);
                Ok(key)
            }

            /// Borrow the key bytes.
            pub fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            /// Mutably borrow the key bytes (e.g. to fill directly from
            /// host randomness or a KDF).
            pub fn as_mut_bytes(&mut self) -> &mut [u8; $len] {
                &mut self.0
            }
        }

        impl Zeroize for $name {
            fn zeroize(&mut self) {
                self.0.as_mut_slice().zeroize();
            }
        }

        impl ZeroizeOnDrop for $name {}

        impl Drop for $name {
            fn drop(&mut self) {
                self.zeroize();
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "([REDACTED])"))
            }
        }
    };
}

define_key_type!(
    /// 256-bit random master key owned by an encryption root.
    MasterKey,
    KEY_LEN
);

define_key_type!(
    /// 256-bit subkey for encrypted tree nodes (`"nxfs-node"`).
    NodeKey,
    KEY_LEN
);

define_key_type!(
    /// 256-bit subkey for encrypted file data blocks (`"nxfs-data"`).
    DataKey,
    KEY_LEN
);

define_key_type!(
    /// 128-bit SipHash-2-4 directory-hash subkey (`"nxfs-dirhash"`).
    DirHashKey,
    DIRHASH_KEY_LEN
);

/// The key slots that this version can open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotType {
    Passphrase,
    KeyFile,
    Recovery,
}

impl SlotType {
    pub const fn as_u8(self) -> u8 {
        match self {
            SlotType::Passphrase => SLOT_PASSPHRASE,
            SlotType::KeyFile => SLOT_KEY_FILE,
            SlotType::Recovery => SLOT_RECOVERY,
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            SLOT_PASSPHRASE => Some(SlotType::Passphrase),
            SLOT_KEY_FILE => Some(SlotType::KeyFile),
            SLOT_RECOVERY => Some(SlotType::Recovery),
            _ => None,
        }
    }
}

/// 256-bit slot-wrapping key tagged with the slot type it belongs to.
pub struct SlotKey {
    kind: SlotType,
    bytes: Box<[u8; KEY_LEN]>,
}

impl SlotKey {
    /// Fallibly allocate a zeroed slot key buffer on the heap.
    pub fn try_new_zeroed(kind: SlotType) -> Result<Self> {
        Ok(Self {
            kind,
            bytes: try_box_zeroed::<KEY_LEN>()?,
        })
    }

    /// Fallibly copy raw slot-key bytes into a heap buffer.
    pub fn from_bytes(kind: SlotType, bytes: &[u8; KEY_LEN]) -> Result<Self> {
        let mut key = Self::try_new_zeroed(kind)?;
        key.bytes.copy_from_slice(bytes);
        Ok(key)
    }

    /// Slot type this key was derived for.
    pub const fn slot_type(&self) -> SlotType {
        self.kind
    }

    /// Borrow the 32-byte slot key.
    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.bytes
    }

    /// Mutably borrow the 32-byte slot key (e.g. for Argon2id output).
    pub fn as_mut_bytes(&mut self) -> &mut [u8; KEY_LEN] {
        &mut self.bytes
    }
}

impl Zeroize for SlotKey {
    fn zeroize(&mut self) {
        self.bytes.as_mut_slice().zeroize();
    }
}

impl ZeroizeOnDrop for SlotKey {}

impl Drop for SlotKey {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for SlotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SlotKey")
            .field(&self.kind)
            .field(&"[REDACTED]")
            .finish()
    }
}

/// Argon2id parameters stored per passphrase slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Argon2Params {
    /// Memory cost in KiB (at least `8 * lanes`).
    pub m_cost_kib: u32,
    /// Iterations (`>= 1`).
    pub t_cost: u32,
    /// Parallelism (`1..=16`).
    pub lanes: u32,
    /// Per-slot random salt.
    pub salt: [u8; SALT_LEN],
}

impl Argon2Params {
    /// Whether they are inside the limits of ENCRYPTION 4. A slot whose
    /// parameters are not is refused when it is used.
    pub const fn is_valid(&self) -> bool {
        self.t_cost >= 1
            && self.t_cost <= MAX_ARGON2_T_COST
            && self.m_cost_kib <= MAX_ARGON2_M_COST_KIB
            && self.lanes >= 1
            && self.lanes <= MAX_ARGON2_LANES
            && self.m_cost_kib >= self.lanes.saturating_mul(8)
    }
}

/// Per-slot KDF parameters stored on disk and authenticated in the slot AAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KdfParams {
    /// Key-file and recovery slots carry no on-disk KDF parameters.
    None,
    /// Passphrase slots carry Argon2id parameters and salt.
    Argon2id(Argon2Params),
}

impl KdfParams {
    pub const fn matches_type(&self, ty: SlotType) -> bool {
        match (ty, self) {
            (SlotType::Passphrase, KdfParams::Argon2id(p)) => p.is_valid(),
            (SlotType::KeyFile | SlotType::Recovery, KdfParams::None) => true,
            _ => false,
        }
    }
}

/// Caller-supplied specification of a new key slot to wrap into an
/// encryption root. Carries the slot key; the engine assigns the slot index
/// and binds the slot to its place.
pub struct NewSlot {
    pub slot_key: SlotKey,
    pub kdf: KdfParams,
    pub nonce: [u8; NONCE_LEN],
}

impl NewSlot {
    pub const fn slot_type(&self) -> SlotType {
        self.slot_key.slot_type()
    }
}

impl Zeroize for NewSlot {
    fn zeroize(&mut self) {
        self.slot_key.zeroize();
        self.nonce.zeroize();
    }
}

impl ZeroizeOnDrop for NewSlot {}

impl Drop for NewSlot {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for NewSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewSlot")
            .field("slot_type", &self.slot_type())
            .field("kdf", &self.kdf)
            .finish_non_exhaustive()
    }
}

/// What can be told about a key slot without a key (`crypt_list_slots`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotInfo {
    pub index: u8,
    /// `None`: of a type or version that this version does not know, or
    /// damaged.
    pub slot_type: Option<SlotType>,
    pub damaged: bool,
    pub kdf: KdfParams,
}

/// The item `(root, CRYPT_ROOT, 1 + index)`, with its bytes as they are on the
/// volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CryptSlot {
    index: u8,
    raw: Vec<u8>,
}

impl CryptSlot {
    pub(crate) const fn new(index: u8, raw: Vec<u8>) -> Self {
        Self { index, raw }
    }

    pub const fn index(&self) -> u8 {
        self.index
    }

    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// `None`: a slot of an unknown version or type.
    pub(crate) fn parse(&self) -> Result<Option<KeySlotRef<'_>>> {
        Ok(KeySlotRef::parse(u64::from(self.index) + 1, &self.raw)?)
    }

    pub fn info(&self) -> SlotInfo {
        let parsed = self.parse();
        let known = parsed.as_ref().ok().and_then(Option::as_ref);
        let slot_type = known.and_then(|s| SlotType::from_u8(s.kind()));
        let kdf = known.map_or(KdfParams::None, kdf_of);
        SlotInfo {
            index: self.index,
            slot_type,
            // (With parameters outside the limits it opens nothing.)
            damaged: parsed.is_err() || slot_type.is_some_and(|t| !kdf.matches_type(t)),
            kdf,
        }
    }

    /// `info().damaged`, or not of the master key that has this commitment.
    pub(crate) fn is_damaged(&self, commitment: &[u8; 32]) -> bool {
        self.info().damaged || matches!(self.parse(), Ok(Some(s)) if s.commitment() != *commitment)
    }

    /// The byte for its type, right or wrong, is that of a recovery key.
    pub(crate) fn says_recovery(&self) -> bool {
        self.raw.get(2) == Some(&SLOT_RECOVERY)
    }

    /// Of a damaged slot: that byte may be what is damaged.
    pub(crate) fn may_be_recovery(&self) -> bool {
        self.says_recovery() || self.parse().is_err()
    }
}

/// Parameters of a known slot; perhaps outside the limits.
fn kdf_of(slot: &KeySlotRef<'_>) -> KdfParams {
    if slot.kind() != SLOT_PASSPHRASE {
        return KdfParams::None;
    }
    match on_disk::Argon2Params::over(slot.params()) {
        Ok(p) => KdfParams::Argon2id(Argon2Params {
            m_cost_kib: p.memory_kib(),
            t_cost: p.passes(),
            lanes: p.lanes(),
            salt: p.salt(),
        }),
        Err(_) => KdfParams::None,
    }
}

/// The item `(root, CRYPT_ROOT, 0)`, with its bytes as they are on the volume:
/// every slot proves all of them.
#[derive(Debug, PartialEq, Eq)]
pub struct RootHeader(Vec<u8>);

impl RootHeader {
    /// For a new subvolume.
    pub fn new() -> Result<Self> {
        let mut b = zeroed(CryptHeaderRef::LEN)?;
        CryptHeaderMut::over(&mut b)?
            .set_version(CRYPT_VERSION)
            .set_cipher(CIPHER_AES_256_GCM_SIV);
        Ok(Self(b))
    }

    /// An unknown version is `NotSupported`; an unknown cipher only when it is
    /// needed ([`Self::known_cipher`]).
    pub fn parse(b: Vec<u8>) -> Result<Self> {
        CryptHeaderRef::parse(&b)?;
        Ok(Self(b))
    }

    pub fn raw(&self) -> &[u8] {
        &self.0
    }

    pub fn cipher(&self) -> u8 {
        self.0[1]
    }

    /// The number of the cipher, if this version has it.
    pub fn known_cipher(&self) -> Result<u8> {
        match self.cipher() {
            CIPHER_AES_256_GCM_SIV => Ok(CIPHER_AES_256_GCM_SIV),
            _ => Err(NxfsError::NotSupported),
        }
    }
}

fn zeroed(len: usize) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    b.try_reserve_exact(len).map_err(|_| no_mem())?;
    b.resize(len, 0);
    Ok(b)
}

/// Compute the 32-byte key commitment `HMAC-SHA256(master, "nxfs-commit")`
/// (ENCRYPTION 3).
#[inline(never)]
pub fn compute_key_commitment(master: &MasterKey) -> Result<[u8; KEY_COMMITMENT_LEN]> {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(master.as_bytes()).map_err(|_| NxfsError::Invalid)?;
    mac.update(COMMITMENT.as_bytes());
    let out = mac.finalize().into_bytes();
    let mut commit = [0u8; KEY_COMMITMENT_LEN];
    commit.copy_from_slice(out.as_slice());
    Ok(commit)
}

/// Verify `expected` against `HMAC-SHA256(master, "nxfs-commit")` in constant
/// time. Any mismatch returns `NxfsError::BadKey`.
#[inline(never)]
pub fn verify_key_commitment(
    master: &MasterKey,
    expected: &[u8; KEY_COMMITMENT_LEN],
) -> Result<()> {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(master.as_bytes()).map_err(|_| NxfsError::Invalid)?;
    mac.update(COMMITMENT.as_bytes());
    mac.verify_slice(expected).map_err(|_| NxfsError::BadKey)
}

/// HKDF-SHA256, extract and expand. `info` is the parts, one after the other.
#[inline(never)]
pub(crate) fn hkdf_sha256(
    salt: Option<&[u8]>,
    ikm: &[u8],
    info: &[&[u8]],
    out: &mut [u8],
) -> Result<()> {
    let (mut prk, hk) = Hkdf::<Sha256>::extract(salt, ikm);
    prk.as_mut_slice().zeroize();
    hk.expand_multi_info(info, out)
        .map_err(|_| NxfsError::Invalid)
}

/// One of the keys that come from the master key (ENCRYPTION 2): `name` is its
/// `info` in `format::sealed`, the number of the cipher follows.
#[inline(never)]
pub(crate) fn derive_key(master: &MasterKey, name: &str, cipher: u8, out: &mut [u8]) -> Result<()> {
    hkdf_sha256(None, master.as_bytes(), &key_info(name, &[cipher]), out)
}

/// The key of the data blocks of a subvolume.
pub fn derive_data_key(master: &MasterKey, cipher: u8) -> Result<DataKey> {
    let mut key = DataKey::try_new_zeroed()?;
    derive_key(master, DATA_KEY, cipher, key.as_mut_bytes())?;
    Ok(key)
}

/// The key of the hashes of names of a subvolume.
pub fn derive_name_key(master: &MasterKey, cipher: u8) -> Result<DirHashKey> {
    let mut key = DirHashKey::try_new_zeroed()?;
    derive_key(master, NAME_KEY, cipher, key.as_mut_bytes())?;
    Ok(key)
}

/// Derive a key-file slot key from raw key-file bytes (at least 32 bytes).
#[inline(never)]
pub fn derive_keyfile_slot_key(file_bytes: &[u8]) -> Result<SlotKey> {
    if file_bytes.len() < MIN_KEYFILE_LEN {
        return Err(NxfsError::Invalid);
    }
    let mut key = SlotKey::try_new_zeroed(SlotType::KeyFile)?;
    let info = [KEY_FILE_SLOT_KEY.as_bytes()];
    hkdf_sha256(None, file_bytes, &info, key.as_mut_bytes())?;
    Ok(key)
}

/// Derive a recovery slot key from the 32 raw recovery bytes.
#[inline(never)]
pub fn derive_recovery_slot_key(recovery_bytes: &[u8; KEY_LEN]) -> Result<SlotKey> {
    let mut key = SlotKey::try_new_zeroed(SlotType::Recovery)?;
    let info = [RECOVERY_SLOT_KEY.as_bytes()];
    hkdf_sha256(None, recovery_bytes, &info, key.as_mut_bytes())?;
    Ok(key)
}

/// An AES-256-GCM-SIV cipher on the heap, to keep its state off the stack (NexOS stack
/// budget). All of its memory is overwritten in the end: the cipher itself overwrites its
/// keys only, and what was on the stack when it was made can be in the bytes that it does
/// not use.
struct BoxedCipher(Vec<Aes256GcmSiv>);

impl BoxedCipher {
    #[inline(never)]
    fn new(key: &[u8; KEY_LEN]) -> Result<Self> {
        let mut slot: Vec<Aes256GcmSiv> = Vec::new();
        slot.try_reserve_exact(1).map_err(|_| no_mem())?;
        slot.push(Aes256GcmSiv::new(AeadKey::<Aes256GcmSiv>::from_slice(key)));
        Ok(BoxedCipher(slot))
    }
}

impl Drop for BoxedCipher {
    #[inline(never)]
    fn drop(&mut self) {
        self.0.clear();
        // (One at a time: a slice would be overwritten byte by byte.)
        for place in self.0.spare_capacity_mut() {
            place.zeroize();
        }
    }
}

/// Encrypt `buf` in place with AES-256-GCM-SIV and return the 16-byte tag.
#[inline(never)]
pub(crate) fn aes_256_gcm_siv_encrypt_detached(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
) -> Result<[u8; TAG_LEN]> {
    let cipher = BoxedCipher::new(key)?;
    let tag = cipher.0[0]
        .encrypt_in_place_detached(Nonce::from_slice(nonce), aad, buf)
        .map_err(|_| NxfsError::Invalid)?;
    let mut out = [0u8; TAG_LEN];
    out.copy_from_slice(tag.as_slice());
    Ok(out)
}

/// Decrypt `buf` in place with AES-256-GCM-SIV; authentication failure
/// returns `NxfsError::BadKey`.
#[inline(never)]
pub(crate) fn aes_256_gcm_siv_decrypt_detached(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; TAG_LEN],
) -> Result<()> {
    let cipher = BoxedCipher::new(key)?;
    cipher.0[0]
        .decrypt_in_place_detached(Nonce::from_slice(nonce), aad, buf, Tag::from_slice(tag))
        .map_err(|_| NxfsError::BadKey)
}

/// The bytes of a new slot `index` of `root` that holds `master`.
#[inline(never)]
pub fn wrap_slot(
    volume_uuid: &[u8; 16],
    root: u64,
    hdr: &RootHeader,
    index: u8,
    spec: &NewSlot,
    master: &MasterKey,
) -> Result<Vec<u8>> {
    hdr.known_cipher()?;
    if usize::from(index) >= MAX_SLOTS || !spec.kdf.matches_type(spec.slot_type()) {
        return Err(NxfsError::Invalid);
    }
    let params_len = match spec.kdf {
        KdfParams::None => 0,
        KdfParams::Argon2id(_) => on_disk::Argon2Params::LEN,
    };
    let mut raw = zeroed(KeySlotRef::LEN + params_len)?;
    KeySlotMut::over(&mut raw)?
        .set_version(CRYPT_VERSION)
        .set_index(index)
        .set_kind(spec.slot_type().as_u8())
        .set_fixed_len(KeySlotRef::LEN as u16)
        .set_params_len(params_len as u16)
        .set_nonce(spec.nonce)
        .set_commitment(compute_key_commitment(master)?);
    if let KdfParams::Argon2id(p) = &spec.kdf {
        on_disk::Argon2ParamsMut::over(&mut raw[KeySlotRef::LEN..])?
            .set_memory_kib(p.m_cost_kib)
            .set_passes(p.t_cost)
            .set_lanes(p.lanes)
            .set_salt(p.salt);
    }
    let aad = aad_of(volume_uuid, root, hdr, &KeySlotRef::over(&raw)?)?;
    // Encrypted in a buffer on the heap that is zeroed when it is dropped: the
    // master key is never on the stack.
    let mut buf = MasterKey::from_bytes(master.as_bytes())?;
    let key = spec.slot_key.as_bytes();
    let tag = aes_256_gcm_siv_encrypt_detached(key, &spec.nonce, &aad, buf.as_mut_bytes())?;
    KeySlotMut::over(&mut raw)?
        .set_wrapped_key(*buf.as_bytes())
        .set_tag(tag);
    Ok(raw)
}

fn aad_of(
    volume_uuid: &[u8; 16],
    root: u64,
    hdr: &RootHeader,
    slot: &KeySlotRef<'_>,
) -> Result<Vec<u8>> {
    let hdr = CryptHeaderRef::parse(&hdr.0)?;
    slot_aad(volume_uuid, root, &hdr, slot).map_err(|_| no_mem())
}

/// The master key in `slot`. Whatever is wrong with the slot, its place or the
/// key: `BadKey`, without saying more. Other errors say nothing about the slot.
#[inline(never)]
pub fn unwrap_slot(
    volume_uuid: &[u8; 16],
    root: u64,
    hdr: &RootHeader,
    slot: &CryptSlot,
    slot_key: &SlotKey,
) -> Result<MasterKey> {
    hdr.known_cipher()?;
    let kind = slot_key.slot_type();
    let s = match slot.parse() {
        Ok(Some(s)) if s.kind() == kind.as_u8() && kdf_of(&s).matches_type(kind) => s,
        _ => return Err(NxfsError::BadKey),
    };
    let aad = aad_of(volume_uuid, root, hdr, &s)?;
    let mut master = MasterKey::from_bytes(&s.wrapped_key())?;
    aes_256_gcm_siv_decrypt_detached(
        slot_key.as_bytes(),
        &s.nonce(),
        &aad,
        master.as_mut_bytes(),
        &s.tag(),
    )?;
    // The cipher alone does not say that a text opens under one key only.
    verify_key_commitment(&master, &s.commitment())?;
    Ok(master)
}
