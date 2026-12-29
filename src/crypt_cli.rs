// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Host CLI commands for `nxfs crypt` (docs/v1/ENCRYPTION.md).
//!
//! Host-only (`cli` feature). Handles `getrandom(2)` entropy, Argon2id
//! passphrase derivation, Crockford base32 recovery keys, `/dev/tty` echo-off
//! prompts, `--*-fd` scripting inputs, `mlock`, and `PR_SET_DUMPABLE 0`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};

use argon2::{Algorithm, Argon2, Block, Params, Version};
use nxfs::NxfsError;
use nxfs::engine::crypt::{
    Argon2Params, CIPHER_AES_256_GCM_SIV, CRYPT_FLAG_LZ4, KEY_LEN, KdfParams, MAX_SLOTS,
    MIN_KEYFILE_LEN, MasterKey, NONCE_LEN, NewSlot, SALT_LEN, SlotKey, SlotType,
    derive_keyfile_slot_key, derive_recovery_slot_key,
};
use nxfs::engine::fs::{UnlockedRoot, Volume};
use nxfs::format::unlock::{
    Argon2Cost, MAX_MEMORY_KIB, MIN_NEW_MEMORY_KIB, NORMAL_COST, recovery_key_from_text,
    recovery_key_to_text,
};
use nxfs::storage::BlockDevice;
use zeroize::{Zeroize, Zeroizing};

use super::{Vol, close, err, mount};

const DEFAULT_ARGON2_MEM_MIB: u32 = NORMAL_COST.memory_kib / 1024;
const MIN_ARGON2_MEM_MIB: u32 = MIN_NEW_MEMORY_KIB / 1024;
const MAX_ARGON2_MEM_MIB: u32 = MAX_MEMORY_KIB / 1024;
const MAX_FD_LINE: usize = 4096;
const MAX_KEYFILE_BYTES: u64 = 1024 * 1024;

const CRYPT_USAGE: &str = "\
Usage:
  nxfs crypt create <IMG> <name> [--passphrase | --passphrase-fd N] [--key-file F]
      [--argon2-mem-mib M] [--recovery-key-out FILE] [--lz4]
  nxfs crypt add-slot <IMG> <name|id>
      (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N)
      (--new-key-file F | --new-passphrase | --new-passphrase-fd N) [--argon2-mem-mib M]
  nxfs crypt remove-slot <IMG> <name|id> <index>
      (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N)
  nxfs crypt list-slots <IMG> <name|id>";

static MLOCK_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_mlock_once() {
    if !MLOCK_WARNED.swap(true, Ordering::AcqRel) {
        eprintln!("nxfs: warning: mlock refused; key material may be swappable");
    }
}

/// Disable core dumps / ptrace attachment while key material is in memory.
fn set_non_dumpable() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: PR_SET_DUMPABLE with argument 0 disables dumpability for this process.
        let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        if rc != 0 {
            eprintln!("nxfs: warning: could not disable core dumps (PR_SET_DUMPABLE)");
        }
    }
}

struct MlockRegion {
    ptr: *const libc::c_void,
    len: usize,
    locked: bool,
}

impl MlockRegion {
    fn lock(buf: &[u8]) -> Self {
        if buf.is_empty() {
            return Self {
                ptr: core::ptr::null(),
                len: 0,
                locked: false,
            };
        }
        let ptr = buf.as_ptr().cast::<libc::c_void>();
        let len = buf.len();
        // SAFETY: `ptr..ptr+len` is a valid live buffer owned by the caller;
        // `unlock()` is invoked before the backing buffer is freed.
        let rc = unsafe { libc::mlock(ptr, len) };
        if rc != 0 {
            warn_mlock_once();
            Self {
                ptr,
                len,
                locked: false,
            }
        } else {
            Self {
                ptr,
                len,
                locked: true,
            }
        }
    }

    /// Deliberately never `munlock`s: Linux page locks are not counted, and
    /// small key buffers share pages, so unlocking one region would unlock
    /// its neighbours (E1 review). The CLI is short-lived; the kernel drops
    /// every lock at exit.
    fn unlock(&mut self) {
        self.locked = false;
    }
}

impl Drop for MlockRegion {
    fn drop(&mut self) {
        self.unlock();
    }
}

/// Heap `MasterKey` kept `mlock`ed; zeroized before `munlock` and free.
struct LockedMasterKey {
    key: MasterKey,
    lock: MlockRegion,
}

impl LockedMasterKey {
    fn new(key: MasterKey) -> Self {
        let lock = MlockRegion::lock(key.as_bytes());
        Self { key, lock }
    }

    fn try_new_zeroed() -> Result<Self, String> {
        let key = MasterKey::try_new_zeroed().map_err(err)?;
        Ok(Self::new(key))
    }

    fn as_key(&self) -> &MasterKey {
        &self.key
    }

    fn as_mut_bytes(&mut self) -> &mut [u8; KEY_LEN] {
        self.key.as_mut_bytes()
    }
}

/// An unlocked root (engine proof of a correct key) whose master key page
/// stays locked in memory while held.
struct LockedUnlock {
    tok: UnlockedRoot,
    lock: MlockRegion,
}

impl LockedUnlock {
    fn new(tok: UnlockedRoot) -> Self {
        let lock = MlockRegion::lock(tok.master().as_bytes());
        Self { tok, lock }
    }
}

impl Drop for LockedUnlock {
    fn drop(&mut self) {
        // The token zeroizes its master key when it is dropped after this.
        self.lock.unlock();
    }
}

impl Drop for LockedMasterKey {
    fn drop(&mut self) {
        self.key.zeroize();
        self.lock.unlock();
    }
}

/// Heap `SlotKey` kept `mlock`ed; zeroized before `munlock` and free.
struct LockedSlotKey {
    key: SlotKey,
    lock: MlockRegion,
}

impl LockedSlotKey {
    fn new(key: SlotKey) -> Self {
        let lock = MlockRegion::lock(key.as_bytes());
        Self { key, lock }
    }

    fn try_new_zeroed(kind: SlotType) -> Result<Self, String> {
        let key = SlotKey::try_new_zeroed(kind).map_err(err)?;
        Ok(Self::new(key))
    }

    fn as_key(&self) -> &SlotKey {
        &self.key
    }

    fn as_mut_bytes(&mut self) -> &mut [u8; KEY_LEN] {
        self.key.as_mut_bytes()
    }

    /// Transfer ownership of the inner `SlotKey` into a `LockedSlots`
    /// container, keeping its heap buffer locked under the returned region.
    fn into_parts(mut self) -> (SlotKey, MlockRegion) {
        // Take the MlockRegion without triggering drop-zeroize on the key:
        // create a dummy empty key and swap, since `self.lock` is replaced
        // with an unlocked region.
        let lock = MlockRegion {
            ptr: self.lock.ptr,
            len: self.lock.len,
            locked: self.lock.locked,
        };
        self.lock.locked = false;
        let dummy = SlotKey::try_new_zeroed(self.key.slot_type())
            .expect("32-byte dummy allocation for swap");
        let key = core::mem::replace(&mut self.key, dummy);
        (key, lock)
    }
}

impl Drop for LockedSlotKey {
    fn drop(&mut self) {
        self.key.zeroize();
        self.lock.unlock();
    }
}

/// Heap-backed 32-byte secret (e.g. raw recovery key) kept `mlock`ed.
struct LockedRaw32 {
    buf: Box<[u8; KEY_LEN]>,
    lock: MlockRegion,
}

impl LockedRaw32 {
    fn new_zeroed() -> Self {
        let buf: Box<[u8; KEY_LEN]> = vec![0u8; KEY_LEN]
            .into_boxed_slice()
            .try_into()
            .expect("fixed 32-byte allocation");
        let lock = MlockRegion::lock(buf.as_slice());
        Self { buf, lock }
    }

    fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.buf
    }

    fn as_mut_bytes(&mut self) -> &mut [u8; KEY_LEN] {
        &mut self.buf
    }
}

impl Drop for LockedRaw32 {
    fn drop(&mut self) {
        self.buf.as_mut_slice().zeroize();
        self.lock.unlock();
    }
}

impl core::fmt::Debug for LockedRaw32 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("LockedRaw32([REDACTED])")
    }
}

/// `mlock`ed collection of `NewSlot`s; zeroizes every slot before `munlock`.
struct LockedSlots {
    slots: Vec<NewSlot>,
    locks: Vec<MlockRegion>,
}

impl LockedSlots {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            locks: Vec::new(),
        }
    }

    fn push(&mut self, locked_key: LockedSlotKey, kdf: KdfParams, nonce: [u8; NONCE_LEN]) {
        let (slot_key, lock) = locked_key.into_parts();
        self.slots.push(NewSlot {
            slot_key,
            kdf,
            nonce,
        });
        self.locks.push(lock);
    }

    fn as_slice(&self) -> &[NewSlot] {
        &self.slots
    }
}

impl Drop for LockedSlots {
    fn drop(&mut self) {
        for s in &mut self.slots {
            s.zeroize();
        }
        self.locks.clear();
    }
}

/// Fill `dst` with cryptographic randomness from `getrandom(2)` (loops
/// until filled; fails hard on any error).
fn fill_random(mut dst: &mut [u8]) -> Result<(), String> {
    while !dst.is_empty() {
        // SAFETY: `dst` is a valid writable byte slice of length `dst.len()`.
        let n = unsafe { libc::getrandom(dst.as_mut_ptr().cast::<libc::c_void>(), dst.len(), 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("getrandom failed: {e}"));
        }
        if n == 0 {
            return Err("getrandom returned 0 bytes".into());
        }
        dst = &mut dst[n as usize..];
    }
    Ok(())
}

fn random_nonce() -> Result<[u8; NONCE_LEN], String> {
    let mut n = [0u8; NONCE_LEN];
    fill_random(&mut n)?;
    Ok(n)
}

fn random_salt() -> Result<[u8; SALT_LEN], String> {
    let mut s = [0u8; SALT_LEN];
    fill_random(&mut s)?;
    Ok(s)
}

/// The recovery key in a line that somebody typed. No message repeats it.
fn decode_recovery_key(line: &[u8]) -> Result<LockedRaw32, String> {
    let text = core::str::from_utf8(line).map_err(|_| "recovery key: this is no text")?;
    let mut key = LockedRaw32::new_zeroed();
    recovery_key_from_text(text, key.as_mut_bytes()).map_err(|e| e.to_string())?;
    Ok(key)
}

/// An empty buffer for `len` bytes of a secret. Its pages are locked before the
/// secret comes, and it is overwritten when it is dropped. It must not grow.
fn secret_buf(len: usize) -> Zeroizing<Vec<u8>> {
    let buf = Zeroizing::new(vec![0; len]);
    MlockRegion::lock(&buf);
    buf
}

/// Read one line from an open file descriptor without closing it and
/// without buffering past the newline.
fn read_line_from_fd(fd: i32) -> Result<Zeroizing<Vec<u8>>, String> {
    read_line_inner(fd, false)
}

/// `cancel_on_intr`: a raw ^C / ^Z byte (the tty has ISIG off while echo is
/// off) aborts the read, so the terminal is always restored by the guard.
fn read_line_inner(fd: i32, cancel_on_intr: bool) -> Result<Zeroizing<Vec<u8>>, String> {
    if fd < 0 {
        return Err("invalid file descriptor".into());
    }
    let mut buf = secret_buf(MAX_FD_LINE + 1);
    let mut len = 0;
    loop {
        let Some(byte) = buf.get_mut(len) else {
            return Err("input line too long".into());
        };
        // SAFETY: `byte` is one writable byte of `buf`.
        let n = unsafe { libc::read(fd, (&raw mut *byte).cast::<libc::c_void>(), 1) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("read from fd {fd} failed: {e}"));
        }
        if n == 0 || *byte == b'\n' {
            break;
        }
        if cancel_on_intr && matches!(*byte, 0x03 | 0x1a | 0x1c) {
            return Err("cancelled".into());
        }
        len += 1;
    }
    if len > 0 && buf[len - 1] == b'\r' {
        len -= 1;
    }
    buf.truncate(len);
    Ok(buf)
}

struct TermiosGuard {
    fd: i32,
    orig: libc::termios,
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        // SAFETY: restores the termios saved by `tcgetattr` for `self.fd`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

/// Prompt on `/dev/tty`, optionally with echo disabled via termios.
fn prompt_tty(prompt: &str, echo_off: bool) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|e| format!("open /dev/tty: {e}"))?;
    let fd = tty.as_raw_fd();
    let _guard = if echo_off {
        // SAFETY: zeroed `termios` is immediately populated by `tcgetattr`.
        let mut orig: libc::termios = unsafe { core::mem::zeroed() };
        // SAFETY: `fd` is an open `/dev/tty` descriptor and `orig` is valid.
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(format!(
                "tcgetattr /dev/tty: {}",
                io::Error::last_os_error()
            ));
        }
        let mut noecho = orig;
        // ISIG off too: ^C arrives as a byte and cancels the read, so a
        // signal can never leave the terminal with echo off.
        noecho.c_lflag &= !(libc::ECHO | libc::ISIG);
        // They end the line, or the read would wait for Enter first.
        noecho.c_cc[libc::VEOL] = 0x03;
        noecho.c_cc[libc::VEOL2] = 0x1c;
        // SAFETY: sets modified termios on the open `/dev/tty` descriptor.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &noecho) } != 0 {
            return Err(format!(
                "tcsetattr /dev/tty: {}",
                io::Error::last_os_error()
            ));
        }
        Some(TermiosGuard { fd, orig })
    } else {
        None
    };
    tty.write_all(prompt.as_bytes())
        .and_then(|()| tty.flush())
        .map_err(|e| format!("write /dev/tty: {e}"))?;
    let line = read_line_inner(fd, echo_off);
    if echo_off {
        let _ = tty.write_all(b"\n");
        let _ = tty.flush();
    }
    line
}

fn read_passphrase_confirm() -> Result<Zeroizing<Vec<u8>>, String> {
    let p1 = prompt_tty("Enter passphrase: ", true)?;
    if p1.is_empty() {
        return Err("passphrase must not be empty".into());
    }
    let p2 = prompt_tty("Confirm passphrase: ", true)?;
    if *p1 != *p2 {
        return Err("passphrases do not match".into());
    }
    Ok(p1)
}

/// `new`: for a new slot, which warns about a bad file.
fn read_keyfile(path: &str, new: bool) -> Result<LockedSlotKey, String> {
    let mut f = File::open(path).map_err(|e| format!("open key file {path}: {e}"))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("stat key file {path}: {e}"))?;
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
    if meta.is_file() && mode & 0o077 != 0 {
        eprintln!(
            "nxfs: warning: other users may use the key file {path} (mode {:03o}): chmod 600 it",
            mode & 0o777
        );
    }
    let len = meta.len();
    if len < MIN_KEYFILE_LEN as u64 {
        return Err(format!(
            "key file {path} must be at least {MIN_KEYFILE_LEN} bytes"
        ));
    }
    if len > MAX_KEYFILE_BYTES {
        return Err(format!(
            "key file {path} is larger than {MAX_KEYFILE_BYTES} bytes"
        ));
    }
    // One byte more: a file that has grown is noticed.
    let mut buf = secret_buf(len as usize + 1);
    let mut have = 0;
    while have < buf.len() {
        match f.read(&mut buf[have..]) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read key file {path}: {e}")),
        }
    }
    if have as u64 != len {
        return Err(format!("key file {path} changed size while being read"));
    }
    buf.truncate(have);
    if new && !looks_random(&buf) {
        eprintln!(
            "nxfs: warning: key file {path} does not look random; whoever can guess it can read the subvolume (make one with: head -c 64 /dev/urandom)"
        );
    }
    Ok(LockedSlotKey::new(
        derive_keyfile_slot_key(&buf).map_err(err)?,
    ))
}

/// Whether a key file can have been made at random (ENCRYPTION 3). It says no to
/// written text, to a pattern, and to few different bytes; base64 and hex pass.
fn looks_random(b: &[u8]) -> bool {
    let words = b
        .iter()
        .all(|c| c.is_ascii_graphic() || c.is_ascii_whitespace())
        && b.trim_ascii().contains(&b' ');
    let mut next = secret_buf(b.len());
    for (n, w) in next.iter_mut().zip(b.windows(2)) {
        *n = w[1].wrapping_sub(w[0]);
    }
    !words && bits_in(b) >= 128.0 && bits_in(&next) >= 128.0
}

/// Bits that the bytes have at most, going by how often each one comes.
fn bits_in(b: &[u8]) -> f64 {
    let mut times = Zeroizing::new([0u32; 256]);
    for &c in b {
        times[usize::from(c)] += 1;
    }
    let all = b.len() as f64;
    let bits = |&n: &u32| f64::from(n) * (all / f64::from(n)).log2();
    times.iter().filter(|n| **n > 0).map(bits).sum()
}

fn derive_passphrase_slot_key(
    passphrase: &[u8],
    params: &Argon2Params,
) -> Result<LockedSlotKey, String> {
    if !params.is_valid() {
        return Err("Argon2id parameters are outside the limits".into());
    }
    let a2_params = Params::new(
        params.m_cost_kib,
        params.t_cost,
        params.lanes,
        Some(KEY_LEN),
    )
    .map_err(|_| "invalid Argon2id parameters".to_string())?;
    let a2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, a2_params);
    let mut key = LockedSlotKey::try_new_zeroed(SlotType::Passphrase)?;
    // (Its last blocks give the key: they are overwritten, and an error is told if they do not fit.)
    let mut blocks = Zeroizing::new(Vec::new());
    let count = a2.params().block_count();
    blocks
        .try_reserve_exact(count)
        .map_err(|_| "not enough memory for the Argon2id key derivation".to_string())?;
    blocks.resize(count, Block::new());
    a2.hash_password_into_with_memory(
        passphrase,
        &params.salt,
        key.as_mut_bytes(),
        blocks.as_mut_slice(),
    )
    .map_err(|_| "Argon2id key derivation failed".to_string())?;
    Ok(key)
}

fn parse_fd(s: &str, flag: &str) -> Result<i32, String> {
    let fd: i32 = s
        .parse()
        .map_err(|_| format!("{flag} requires a non-negative file descriptor number"))?;
    if fd < 0 {
        return Err(format!(
            "{flag} requires a non-negative file descriptor number"
        ));
    }
    Ok(fd)
}

fn parse_argon2_mem_mib(s: &str) -> Result<u32, String> {
    let m: u32 = s
        .parse()
        .map_err(|_| "--argon2-mem-mib must be a number".to_string())?;
    if !(MIN_ARGON2_MEM_MIB..=MAX_ARGON2_MEM_MIB).contains(&m) {
        return Err(format!(
            "--argon2-mem-mib must be between {MIN_ARGON2_MEM_MIB} and {MAX_ARGON2_MEM_MIB}"
        ));
    }
    Ok(m)
}

#[derive(Clone, Debug)]
enum PassphraseSource {
    Tty,
    Fd(i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UnlockSource {
    KeyFile(String),
    PassphraseTty,
    PassphraseFd(i32),
    RecoveryTty,
    RecoveryFd(i32),
}

#[derive(Clone, Debug)]
enum NewSlotSource {
    KeyFile(String),
    PassphraseTty,
    PassphraseFd(i32),
}

fn resolve_encrypted_subvol<D: BlockDevice>(
    v: &mut Volume<D>,
    target: &str,
) -> Result<u64, String> {
    let (id, damaged) = find_encrypted_subvol(v, target)?;
    if damaged {
        return Err(format!(
            "subvolume {target} is damaged: repair the volume first, if possible with this key (nxfs repair --unlock)"
        ));
    }
    Ok(id)
}

/// Its number, and whether its item is damaged.
fn find_encrypted_subvol<D: BlockDevice>(
    v: &mut Volume<D>,
    target: &str,
) -> Result<(u64, bool), String> {
    let list = v.list_subvols().map_err(err)?;
    let found = list
        .iter()
        .find(|s| !s.deleting && s.name == target.as_bytes())
        .or_else(|| {
            let id = target.parse::<u64>().ok()?;
            list.iter().find(|s| !s.deleting && s.id == id)
        })
        .ok_or_else(|| format!("subvolume {target} not found"))?;
    if !found.encrypted {
        return Err(format!("subvolume {target} is not encrypted"));
    }
    Ok((found.id, found.damaged))
}

fn unlock_root<D: BlockDevice>(
    v: &mut Volume<D>,
    root_id: u64,
    src: &UnlockSource,
) -> Result<LockedUnlock, String> {
    // Before anything is asked or computed: no key can help.
    let cipher = v.crypt_cipher(root_id).map_err(err)?;
    if cipher != CIPHER_AES_256_GCM_SIV {
        return Err(format!("cipher {cipher} is not known to this version"));
    }
    match src {
        UnlockSource::KeyFile(path) => {
            let sk = read_keyfile(path, false)?;
            let tok = v.crypt_unlock_check(root_id, sk.as_key()).map_err(err)?;
            Ok(LockedUnlock::new(tok))
        }
        UnlockSource::RecoveryTty | UnlockSource::RecoveryFd(_) => {
            let line = match src {
                UnlockSource::RecoveryTty => prompt_tty("Enter recovery key: ", true)?,
                UnlockSource::RecoveryFd(fd) => read_line_from_fd(*fd)?,
                _ => unreachable!(),
            };
            let raw = decode_recovery_key(&line)?;
            drop(line);
            let sk = LockedSlotKey::new(derive_recovery_slot_key(raw.as_bytes()).map_err(err)?);
            drop(raw);
            let tok = v.crypt_unlock_check(root_id, sk.as_key()).map_err(err)?;
            Ok(LockedUnlock::new(tok))
        }
        UnlockSource::PassphraseTty | UnlockSource::PassphraseFd(_) => {
            let pass = match src {
                UnlockSource::PassphraseTty => prompt_tty("Enter passphrase: ", true)?,
                UnlockSource::PassphraseFd(fd) => read_line_from_fd(*fd)?,
                _ => unreachable!(),
            };
            for slot in v.crypt_list_slots(root_id).map_err(err)? {
                let KdfParams::Argon2id(params) = slot.kdf else {
                    continue;
                };
                if slot.damaged || !cost_accepted(slot.index, &params) {
                    continue;
                }
                // A slot whose parameters fail cannot stop the others
                // from being tried (E1 review).
                let Ok(sk) = derive_passphrase_slot_key(&pass, &params) else {
                    continue;
                };
                match v.crypt_unlock_check(root_id, sk.as_key()) {
                    Ok(tok) => return Ok(LockedUnlock::new(tok)),
                    Err(NxfsError::BadKey) => {}
                    Err(e) => return Err(err(e)),
                }
            }
            Err(err(NxfsError::BadKey))
        }
    }
}

/// Ask before a slot takes far more memory or time than usual (ENCRYPTION 4).
fn cost_accepted(slot: u8, p: &Argon2Params) -> bool {
    let cost = Argon2Cost {
        memory_kib: p.m_cost_kib,
        passes: p.t_cost,
        lanes: p.lanes,
    };
    if !p.is_valid() || !cost.is_unusual() {
        return true;
    }
    let what = format!(
        "slot {slot} needs {} MiB of memory and {} passes",
        cost.memory_kib / 1024,
        cost.passes
    );
    let answer = prompt_tty(
        &format!("Key {what}, far more than usual. Try it? [y/N] "),
        false,
    );
    let yes = answer.is_ok_and(|a| a.trim_ascii().eq_ignore_ascii_case(b"y"));
    if !yes {
        eprintln!("nxfs: passed over: key {what}");
    }
    yes
}

/// Write the formatted recovery key to `path` with `O_CREAT | O_EXCL`, mode
/// `0600`, and `fsync`. Refuses to overwrite an existing file.
fn write_recovery_key_file(path: &str, formatted: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("create recovery key file {path}: {e}"))?;
    let write_res = file
        .write_all(formatted.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all());
    if let Err(e) = write_res {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("write recovery key file {path}: {e}"));
    }
    // The file's directory entry must be durable before the volume commit:
    // a power cut must not keep the subvolume and lose its recovery key.
    let dir = match std::path::Path::new(path).parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => std::path::Path::new("."),
    };
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("fsync {}: {e}", dir.display()))?;
    Ok(())
}

/// Show the recovery key once on `/dev/tty` (never stderr, which may be a
/// log file) and require the user to type back its last 5-character group.
fn confirm_recovery_key_tty(formatted: &str) -> Result<(), String> {
    let last_group = formatted
        .rsplit('-')
        .next()
        .ok_or_else(|| "internal error formatting recovery key".to_string())?;
    {
        let mut tty = OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .map_err(|e| format!("open /dev/tty: {e}"))?;
        // In parts: put together, the key would be copied to the heap again.
        for part in [
            "Recovery key (shown once - save it in a safe place):\n  ",
            formatted,
            "\n",
        ] {
            tty.write_all(part.as_bytes())
                .and_then(|()| tty.flush())
                .map_err(|e| format!("write /dev/tty: {e}"))?;
        }
    }
    let typed = prompt_tty(
        "Type the last 5-character group to confirm you saved it: ",
        false,
    )?;
    let trimmed = core::str::from_utf8(&typed)
        .map_err(|_| "recovery key confirmation did not match".to_string())?
        .trim();
    if !trimmed.eq_ignore_ascii_case(last_group) {
        return Err("recovery key confirmation did not match; creation aborted".into());
    }
    Ok(())
}

fn cmd_crypt_create(args: &[String]) -> Result<(), String> {
    let img = args.first().ok_or(CRYPT_USAGE)?;
    let name = args.get(1).ok_or(CRYPT_USAGE)?;
    let mut passphrase: Option<PassphraseSource> = None;
    let mut key_files: Vec<String> = Vec::new();
    let mut argon2_mem_mib = DEFAULT_ARGON2_MEM_MIB;
    let mut recovery_out: Option<String> = None;
    let mut lz4 = false;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--passphrase" => {
                if passphrase.is_some() {
                    return Err("specify at most one of --passphrase or --passphrase-fd".into());
                }
                passphrase = Some(PassphraseSource::Tty);
            }
            "--passphrase-fd" => {
                if passphrase.is_some() {
                    return Err("specify at most one of --passphrase or --passphrase-fd".into());
                }
                i += 1;
                let fd = parse_fd(args.get(i).ok_or(CRYPT_USAGE)?, "--passphrase-fd")?;
                passphrase = Some(PassphraseSource::Fd(fd));
            }
            "--key-file" => {
                i += 1;
                key_files.push(args.get(i).ok_or(CRYPT_USAGE)?.clone());
            }
            "--argon2-mem-mib" => {
                i += 1;
                argon2_mem_mib = parse_argon2_mem_mib(args.get(i).ok_or(CRYPT_USAGE)?)?;
            }
            "--recovery-key-out" => {
                if recovery_out.is_some() {
                    return Err("--recovery-key-out specified more than once".into());
                }
                i += 1;
                recovery_out = Some(args.get(i).ok_or(CRYPT_USAGE)?.clone());
            }
            "--lz4" => lz4 = true,
            other => return Err(format!("unknown option {other}\n{CRYPT_USAGE}")),
        }
        i += 1;
    }

    if passphrase.is_none() && key_files.is_empty() {
        return Err(
            "crypt create requires at least one of --passphrase, --passphrase-fd, or --key-file"
                .into(),
        );
    }
    let planned_slots = usize::from(passphrase.is_some()) + key_files.len() + 1;
    if planned_slots > MAX_SLOTS {
        return Err(format!("at most {MAX_SLOTS} key slots are allowed"));
    }

    set_non_dumpable();

    let mut vol = mount(img, false)?;
    // Fail early before reading secrets or creating the recovery-key file
    // if the name is already taken.
    let exists = with_vol!(vol, v => v.list_subvols())
        .map_err(err)?
        .iter()
        .any(|s| s.name == name.as_bytes());
    if exists {
        return Err(err(NxfsError::Exist));
    }

    let mut slots = LockedSlots::new();

    if let Some(src) = passphrase {
        let pass = match src {
            PassphraseSource::Tty => read_passphrase_confirm()?,
            PassphraseSource::Fd(fd) => {
                let p = read_line_from_fd(fd)?;
                if p.is_empty() {
                    return Err("passphrase must not be empty".into());
                }
                p
            }
        };
        let params = Argon2Params {
            m_cost_kib: argon2_mem_mib * 1024,
            t_cost: NORMAL_COST.passes,
            lanes: NORMAL_COST.lanes,
            salt: random_salt()?,
        };
        let sk = derive_passphrase_slot_key(&pass, &params)?;
        drop(pass);
        slots.push(sk, KdfParams::Argon2id(params), random_nonce()?);
    }

    for kf in &key_files {
        let sk = read_keyfile(kf, true)?;
        slots.push(sk, KdfParams::None, random_nonce()?);
    }

    // Mandatory recovery slot.
    let mut recovery_raw = LockedRaw32::new_zeroed();
    fill_random(recovery_raw.as_mut_bytes())?;
    let recovery_text = recovery_key_to_text(recovery_raw.as_bytes());
    MlockRegion::lock(recovery_text.as_bytes());
    let recovery_sk =
        LockedSlotKey::new(derive_recovery_slot_key(recovery_raw.as_bytes()).map_err(err)?);
    drop(recovery_raw);
    slots.push(recovery_sk, KdfParams::None, random_nonce()?);

    let mut master = LockedMasterKey::try_new_zeroed()?;
    fill_random(master.as_mut_bytes())?;

    // Save or confirm the recovery key before committing to the image.
    let wrote_recovery_file = match recovery_out.as_deref() {
        Some(path) => {
            write_recovery_key_file(path, &recovery_text)?;
            Some(path)
        }
        None => {
            confirm_recovery_key_tty(&recovery_text)?;
            None
        }
    };
    drop(recovery_text);

    let flags = if lz4 { CRYPT_FLAG_LZ4 } else { 0 };
    let slot_count = slots.as_slice().len();
    let owner = super::invoking_user();
    let create_res = with_vol!(
        vol,
        v => v.crypt_create_with(name.as_bytes(), master.as_key(), slots.as_slice(), flags, owner)
    );
    drop(slots);
    drop(master);

    let id = match create_res {
        Ok(id) => id,
        Err(e) => {
            if let Some(path) = wrote_recovery_file {
                if e == NxfsError::Exist || with_vol!(vol, v => was_not_created(v, name)) {
                    let _ = fs::remove_file(path);
                } else {
                    eprintln!(
                        "nxfs: kept recovery key file {path}: the subvolume may have been created"
                    );
                }
            }
            return Err(err(e));
        }
    };
    close(vol)?;
    println!("nxfs: created encrypted subvolume {name} (id {id}, {slot_count} key slots)");
    Ok(())
}

/// Whether subvolume `name`, whose creation failed, certainly does not exist:
/// only then may its recovery key go. After an error while the commit slot was
/// written nobody knows (`needs_remount`), and this session shows the state before.
fn was_not_created<D: BlockDevice>(v: &mut Volume<D>, name: &str) -> bool {
    let there = v.list_subvols();
    !v.needs_remount() && there.is_ok_and(|l| l.iter().all(|s| s.name != name.as_bytes()))
}

fn parse_unlock_arg(
    args: &[String],
    i: &mut usize,
    unlock: &mut Option<UnlockSource>,
) -> Result<bool, String> {
    let set = |unlock: &mut Option<UnlockSource>, val: UnlockSource| -> Result<bool, String> {
        if unlock.is_some() {
            return Err("specify only one unlock option".into());
        }
        *unlock = Some(val);
        Ok(true)
    };
    match args[*i].as_str() {
        "--key-file" => {
            *i += 1;
            let p = args.get(*i).ok_or(CRYPT_USAGE)?.clone();
            set(unlock, UnlockSource::KeyFile(p))
        }
        "--passphrase" => set(unlock, UnlockSource::PassphraseTty),
        "--passphrase-fd" => {
            *i += 1;
            let fd = parse_fd(args.get(*i).ok_or(CRYPT_USAGE)?, "--passphrase-fd")?;
            set(unlock, UnlockSource::PassphraseFd(fd))
        }
        "--recovery-key" => set(unlock, UnlockSource::RecoveryTty),
        "--recovery-key-fd" => {
            *i += 1;
            let fd = parse_fd(args.get(*i).ok_or(CRYPT_USAGE)?, "--recovery-key-fd")?;
            set(unlock, UnlockSource::RecoveryFd(fd))
        }
        _ => Ok(false),
    }
}

/// `--unlock <name|id>` and the key option that follows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnlockArg {
    target: String,
    src: Option<UnlockSource>,
}

impl UnlockArg {
    #[cfg(feature = "fuse")]
    pub(crate) fn target(&self) -> &str {
        &self.target
    }
}

/// Parse `--unlock <name|id>`, or a key option for the `--unlock` before it.
/// `Ok(false)`: some other argument.
pub(crate) fn parse_unlock(
    args: &[String],
    i: &mut usize,
    out: &mut Vec<UnlockArg>,
) -> Result<bool, String> {
    if args[*i] == "--unlock" {
        *i += 1;
        let target = args
            .get(*i)
            .ok_or("--unlock requires a subvolume name or id")?
            .clone();
        out.push(UnlockArg { target, src: None });
        return Ok(true);
    }
    let flag = &args[*i];
    let mut stray = None;
    let src = out.last_mut().map_or(&mut stray, |u| &mut u.src);
    let known = parse_unlock_arg(args, i, src)?;
    if stray.is_some() {
        return Err(format!("{flag} needs --unlock <name|id> before it"));
    }
    Ok(known)
}

/// Every `--unlock` must have its key option; checked before anything is
/// opened or asked.
pub(crate) fn check_unlock_args(list: &[UnlockArg]) -> Result<(), String> {
    match list.iter().find(|u| u.src.is_none()) {
        Some(u) => Err(format!(
            "--unlock {} needs a key option: --key-file F, --passphrase, --passphrase-fd N, --recovery-key or --recovery-key-fd N",
            u.target
        )),
        None => Ok(()),
    }
}

fn open_unlock_arg<D: BlockDevice>(
    v: &mut Volume<D>,
    arg: &UnlockArg,
    may_be_damaged: bool,
) -> Result<LockedUnlock, String> {
    set_non_dumpable();
    let root = match may_be_damaged {
        true => find_encrypted_subvol(v, &arg.target)?.0,
        false => resolve_encrypted_subvol(v, &arg.target)?,
    };
    let src = arg.src.as_ref().ok_or(CRYPT_USAGE)?;
    unlock_root(v, root, src).map_err(|e| format!("unlock {}: {e}", arg.target))
}

/// Unlock subvolumes for `fsck` and `repair`. Returns a finding for each one
/// whose key is right but whose tree cannot be opened: the volume can still
/// be checked, so that is not an error here.
pub(crate) fn unlock_for_check<D: BlockDevice>(
    v: &mut Volume<D>,
    list: &[UnlockArg],
    repair: bool,
) -> Result<Vec<String>, String> {
    let mut damaged = Vec::new();
    for arg in list {
        let target = &arg.target;
        let (_, contradicts) = find_encrypted_subvol(v, target)?;
        let unlocked = open_unlock_arg(v, arg, true)?;
        let r = match repair {
            true => v.crypt_unlock_for_repair(&unlocked.tok),
            false if contradicts => {
                damaged.push(format!(
                    "encrypted subvolume {target}: the key is right, but the fields of its item contradict each other (contents not checked). A repair with this key puts that right"
                ));
                continue;
            }
            false => v.crypt_unlock_with(&unlocked.tok),
        };
        match r {
            Ok(()) => {}
            Err(NxfsError::Corrupted | NxfsError::Io) => damaged.push(format!(
                "encrypted subvolume {target}: the key is right, but its root node is damaged or unreadable (contents not checked)"
            )),
            Err(e) => return Err(format!("unlock {target}: {}", err(e))),
        }
    }
    Ok(damaged)
}

/// Resolve the encrypted subvolume named by `--unlock` without prompting for
/// or reading any key material.
#[cfg(feature = "fuse")]
pub(crate) fn resolve_unlock_target<D: BlockDevice>(
    v: &mut Volume<D>,
    arg: &UnlockArg,
) -> Result<u64, String> {
    resolve_encrypted_subvol(v, &arg.target)
}

/// Unlock one subvolume and make it the tree the mount shows.
#[cfg(feature = "fuse")]
pub(crate) fn unlock_for_mount<D: BlockDevice>(
    v: &mut Volume<D>,
    arg: &UnlockArg,
) -> Result<(), String> {
    let unlocked = open_unlock_arg(v, arg, false)?;
    match v.crypt_mount(&unlocked.tok) {
        Ok(()) => Ok(()),
        Err(NxfsError::NotSupported) if v.compress_enabled() => Err(format!(
            "unlock {}: -o compress requires an encrypted subvolume created with `nxfs crypt create --lz4`",
            arg.target
        )),
        Err(e) => Err(format!("unlock {}: {}", arg.target, err(e))),
    }
}

fn cmd_crypt_add_slot(args: &[String]) -> Result<(), String> {
    let img = args.first().ok_or(CRYPT_USAGE)?;
    let target = args.get(1).ok_or(CRYPT_USAGE)?;
    let mut unlock: Option<UnlockSource> = None;
    let mut new_src: Option<NewSlotSource> = None;
    let mut argon2_mem_mib = DEFAULT_ARGON2_MEM_MIB;

    let mut i = 2;
    while i < args.len() {
        if parse_unlock_arg(args, &mut i, &mut unlock)? {
            i += 1;
            continue;
        }
        let set_new =
            |new_src: &mut Option<NewSlotSource>, val: NewSlotSource| -> Result<(), String> {
                if new_src.is_some() {
                    return Err("specify only one new-slot option".into());
                }
                *new_src = Some(val);
                Ok(())
            };
        match args[i].as_str() {
            "--new-key-file" => {
                i += 1;
                let p = args.get(i).ok_or(CRYPT_USAGE)?.clone();
                set_new(&mut new_src, NewSlotSource::KeyFile(p))?;
            }
            "--new-passphrase" => set_new(&mut new_src, NewSlotSource::PassphraseTty)?,
            "--new-passphrase-fd" => {
                i += 1;
                let fd = parse_fd(args.get(i).ok_or(CRYPT_USAGE)?, "--new-passphrase-fd")?;
                set_new(&mut new_src, NewSlotSource::PassphraseFd(fd))?;
            }
            "--argon2-mem-mib" => {
                i += 1;
                argon2_mem_mib = parse_argon2_mem_mib(args.get(i).ok_or(CRYPT_USAGE)?)?;
            }
            other => return Err(format!("unknown option {other}\n{CRYPT_USAGE}")),
        }
        i += 1;
    }

    let unlock = unlock.ok_or("crypt add-slot requires an unlock option")?;
    let new_src = new_src.ok_or("crypt add-slot requires a new-slot option")?;

    set_non_dumpable();

    let mut vol = mount(img, false)?;
    let root_id = with_vol!(vol, v => resolve_encrypted_subvol(v, target))?;
    let unlocked = with_vol!(vol, v => unlock_root(v, root_id, &unlock))?;

    let mut new_slots = LockedSlots::new();
    match new_src {
        NewSlotSource::KeyFile(path) => {
            let sk = read_keyfile(&path, true)?;
            new_slots.push(sk, KdfParams::None, random_nonce()?);
        }
        NewSlotSource::PassphraseTty | NewSlotSource::PassphraseFd(_) => {
            let pass = match new_src {
                NewSlotSource::PassphraseTty => read_passphrase_confirm()?,
                NewSlotSource::PassphraseFd(fd) => {
                    let p = read_line_from_fd(fd)?;
                    if p.is_empty() {
                        return Err("passphrase must not be empty".into());
                    }
                    p
                }
                _ => unreachable!(),
            };
            let params = Argon2Params {
                m_cost_kib: argon2_mem_mib * 1024,
                t_cost: NORMAL_COST.passes,
                lanes: NORMAL_COST.lanes,
                salt: random_salt()?,
            };
            let sk = derive_passphrase_slot_key(&pass, &params)?;
            drop(pass);
            new_slots.push(sk, KdfParams::Argon2id(params), random_nonce()?);
        }
    }

    let idx = with_vol!(
        vol,
        v => v.crypt_add_slot(&unlocked.tok, &new_slots.as_slice()[0])
    )
    .map_err(err)?;
    drop(new_slots);
    drop(unlocked);
    close(vol)?;
    println!("nxfs: added slot {idx} to subvolume {root_id}");
    Ok(())
}

fn cmd_crypt_remove_slot(args: &[String]) -> Result<(), String> {
    let img = args.first().ok_or(CRYPT_USAGE)?;
    let target = args.get(1).ok_or(CRYPT_USAGE)?;
    let index: u8 = args
        .get(2)
        .ok_or(CRYPT_USAGE)?
        .parse()
        .map_err(|_| "slot index must be a number (0..8)".to_string())?;
    let mut unlock: Option<UnlockSource> = None;

    let mut i = 3;
    while i < args.len() {
        if parse_unlock_arg(args, &mut i, &mut unlock)? {
            i += 1;
            continue;
        }
        return Err(format!("unknown option {}\n{CRYPT_USAGE}", args[i]));
    }

    let unlock = unlock.ok_or("crypt remove-slot requires an unlock option")?;

    set_non_dumpable();

    let mut vol = mount(img, false)?;
    let root_id = with_vol!(vol, v => resolve_encrypted_subvol(v, target))?;
    // The engine requires proof of a correct key to remove a slot.
    let unlocked = with_vol!(vol, v => unlock_root(v, root_id, &unlock))?;
    let res = with_vol!(vol, v => v.crypt_remove_slot(&unlocked.tok, index));
    drop(unlocked);
    res.map_err(err)?;
    close(vol)?;
    println!("nxfs: removed slot {index} from subvolume {root_id}");
    Ok(())
}

fn cmd_crypt_list_slots(args: &[String]) -> Result<(), String> {
    let img = args.first().ok_or(CRYPT_USAGE)?;
    let target = args.get(1).ok_or(CRYPT_USAGE)?;
    if args.len() > 2 {
        return Err(format!("unknown option {}\n{CRYPT_USAGE}", args[2]));
    }
    let mut vol = mount(img, true)?;
    let root_id = with_vol!(vol, v => resolve_encrypted_subvol(v, target))?;
    let (slots, cipher) = with_vol!(
        vol,
        v => (v.crypt_list_slots(root_id), v.crypt_cipher(root_id))
    );
    let slots = slots.map_err(err)?;
    let cipher = match cipher.map_err(err)? {
        CIPHER_AES_256_GCM_SIV => "aes-256-gcm-siv".to_string(),
        n => format!("{n}, not known to this version"),
    };
    println!("subvolume {root_id} (cipher {cipher}):");
    for s in slots {
        if s.damaged {
            println!("  slot {}: damaged", s.index);
            continue;
        }
        match s.kdf {
            KdfParams::Argon2id(p) => {
                println!(
                    "  slot {}: passphrase (argon2id m={} KiB, t={}, lanes={})",
                    s.index, p.m_cost_kib, p.t_cost, p.lanes
                );
            }
            KdfParams::None => {
                let kind = match s.slot_type {
                    Some(SlotType::KeyFile) => "key-file",
                    Some(SlotType::Recovery) => "recovery",
                    Some(SlotType::Passphrase) => "passphrase",
                    None => "not known to this version",
                };
                println!("  slot {}: {kind}", s.index);
            }
        }
    }
    Ok(())
}

pub(crate) fn cmd_crypt(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = args.get(1..).unwrap_or(&[]);
    match sub {
        "create" => cmd_crypt_create(rest),
        "add-slot" => cmd_crypt_add_slot(rest),
        "remove-slot" => cmd_crypt_remove_slot(rest),
        "list-slots" => cmd_crypt_list_slots(rest),
        _ => Err(CRYPT_USAGE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use nxfs::engine::format::{Key, ROOT_TREE, T_CRYPT_ROOT, T_SUBVOL};
    use nxfs::storage::MemoryDisk;

    use super::*;

    #[test]
    fn a_typed_recovery_key_is_read_or_refused_with_the_reason() {
        let raw: [u8; KEY_LEN] =
            core::array::from_fn(|i| (i as u8).wrapping_mul(17).wrapping_add(3));
        let text = recovery_key_to_text(&raw);
        let typed = text.to_lowercase().replace('-', "  ");
        let key = decode_recovery_key(typed.as_bytes()).unwrap();
        assert_eq!(key.as_bytes(), &raw);
        let refused = |typed: &[u8], why: &str| {
            let e = decode_recovery_key(typed).unwrap_err();
            assert!(e.contains(why), "{e}");
        };
        refused(b"\xff\xfe", "no text");
        refused(&text.as_bytes()[1..], "54 characters");
        // The last three bits are never set: an error that says so.
        let last = text.len() - 1;
        refused(format!("{}1", &text[..last]).as_bytes(), "last character");
        let first = if text.starts_with('0') { "1" } else { "0" };
        refused(format!("{first}{}", &text[1..]).as_bytes(), "check bytes");
    }

    #[test]
    fn a_key_file_that_can_be_guessed_does_not_look_random() {
        let mut key = [0; 64];
        for len in [32, 33, 48, 64] {
            for _ in 0..200 {
                fill_random(&mut key[..len]).unwrap();
                assert!(looks_random(&key[..len]), "{key:?}");
            }
        }
        let hex: String = key[..32].iter().map(|b| format!("{b:02x}")).collect();
        assert!(looks_random(format!("{hex}\n").as_bytes()));
        assert!(!looks_random(&[0; 64]));
        assert!(!looks_random(&b"ab".repeat(40)));
        assert!(!looks_random(&core::array::from_fn::<u8, 200, _>(
            |i| i as u8
        )));
        assert!(!looks_random(
            b"The quick brown fox jumps over the lazy dog, twice.\n"
        ));
    }

    /// Made with `openssl kdf`, which has an Argon2 of its own.
    #[test]
    fn a_passphrase_gives_the_key_that_argon2id_defines() {
        let params = Argon2Params {
            m_cost_kib: 64,
            t_cost: 3,
            lanes: 1,
            salt: [2; SALT_LEN],
        };
        let key = derive_passphrase_slot_key(&[1; 32], &params).unwrap();
        let made: [u8; KEY_LEN] = [
            0x70, 0x7a, 0xea, 0x7c, 0x0b, 0x5b, 0x92, 0xa3, 0xb0, 0x5d, 0x30, 0x31, 0x4f, 0x06,
            0xc6, 0xa2, 0xc1, 0x55, 0xef, 0xeb, 0x2b, 0xca, 0x81, 0x89, 0x4e, 0x33, 0x31, 0x9f,
            0x5e, 0x31, 0x59, 0x0b,
        ];
        assert_eq!(key.as_key().as_bytes(), &made);
        let far = Argon2Params {
            t_cost: 17,
            ..params
        };
        assert!(derive_passphrase_slot_key(&[1; 32], &far).is_err());
    }

    #[test]
    fn new_passphrase_slots_have_at_least_64_mib() {
        assert_eq!(DEFAULT_ARGON2_MEM_MIB, 256);
        assert!(parse_argon2_mem_mib("63").is_err());
        assert_eq!(parse_argon2_mem_mib("64"), Ok(64));
        assert_eq!(parse_argon2_mem_mib("4096"), Ok(4096));
        assert!(parse_argon2_mem_mib("4097").is_err());
    }

    /// A subvolume with these passphrases and a recovery key, and its id.
    fn volume(passphrases: &[&[u8]]) -> (Volume<MemoryDisk>, u64) {
        let dev = MemoryDisk::new(4096);
        let mut v = Volume::format(dev, [7; 16], [8; 16], (1000, 0)).unwrap();
        let mut slots = LockedSlots::new();
        for p in passphrases {
            let params = Argon2Params {
                m_cost_kib: 64,
                t_cost: 1,
                lanes: 1,
                salt: random_salt().unwrap(),
            };
            let key = derive_passphrase_slot_key(p, &params).unwrap();
            slots.push(key, KdfParams::Argon2id(params), random_nonce().unwrap());
        }
        let key = LockedSlotKey::new(derive_recovery_slot_key(&[9; KEY_LEN]).unwrap());
        slots.push(key, KdfParams::None, random_nonce().unwrap());
        let master = MasterKey::from_bytes(&[3; KEY_LEN]).unwrap();
        let id = v
            .crypt_create_with(b"enc", &master, slots.as_slice(), 0, (0, 0))
            .unwrap();
        (v, id)
    }

    /// Change the item of the header (0) or of a slot (its index and 1).
    fn change(v: &mut Volume<MemoryDisk>, id: u64, item: u64, f: impl FnOnce(&mut [u8])) {
        let key = Key::new(id, T_CRYPT_ROOT, item);
        let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
        f(&mut raw);
        v.store.begin().unwrap();
        v.store.insert(ROOT_TREE, key, &raw).unwrap();
        v.store.commit((2000, 0)).unwrap();
    }

    /// The item of one encrypted subvolume is damaged: the others are unlocked
    /// all the same, and the message for that one says what to do.
    #[test]
    fn a_damaged_subvolume_does_not_stop_the_others() {
        let (mut v, id) = volume(&[b"one"]);
        let key = Key::new(id, T_SUBVOL, 0);
        let mut raw = v.store.get(ROOT_TREE, &key).unwrap().unwrap();
        raw[160] ^= 1; // `crypt_root`
        v.store.begin().unwrap();
        v.store.insert(ROOT_TREE, key, &raw).unwrap();
        v.store.commit((2000, 0)).unwrap();
        let params = Argon2Params {
            m_cost_kib: 64,
            t_cost: 1,
            lanes: 1,
            salt: [2; 32],
        };
        let mut slots = LockedSlots::new();
        let key = derive_passphrase_slot_key(b"two", &params).unwrap();
        slots.push(key, KdfParams::Argon2id(params), [6; 12]);
        let key = derive_recovery_slot_key(&[9; KEY_LEN]).unwrap();
        slots.push(LockedSlotKey::new(key), KdfParams::None, [7; 12]);
        let master = MasterKey::from_bytes(&[4; KEY_LEN]).unwrap();
        let new = v.crypt_create_with(b"new", &master, slots.as_slice(), 0, (0, 0));
        assert_eq!(resolve_encrypted_subvol(&mut v, "new"), new.map_err(err));
        let (src, _file) = typed(b"two\n");
        let arg = UnlockArg {
            target: "new".into(),
            src: Some(src),
        };
        assert!(unlock_for_check(&mut v, &[arg], false).unwrap().is_empty());
        let said = resolve_encrypted_subvol(&mut v, "enc").unwrap_err();
        assert!(said.contains("repair the volume first"), "{said}");
        // A check says what the key can do, and a repair does it.
        for repair in [false, true] {
            let (src, _file) = typed(b"one\n");
            let arg = UnlockArg {
                target: "enc".into(),
                src: Some(src),
            };
            let found = unlock_for_check(&mut v, &[arg], repair).unwrap();
            assert_eq!(found.is_empty(), repair, "{found:?}");
            assert!(repair || found[0].contains("contradict"), "{found:?}");
        }
        assert!(v.repair(Default::default()).unwrap().after.ok());
        assert_eq!(resolve_encrypted_subvol(&mut v, "enc"), Ok(id));
        assert!(v.crypt_is_unlocked(id));
    }

    fn typed(line: &[u8]) -> (UnlockSource, File) {
        let (r, mut w) = io::pipe().unwrap();
        w.write_all(line).unwrap();
        let r = File::from(std::os::fd::OwnedFd::from(r));
        (UnlockSource::PassphraseFd(r.as_raw_fd()), r)
    }

    /// Its flush number `fails` from now on returns an error, although all that
    /// was written is there.
    #[derive(Clone)]
    struct BadFlush {
        disk: MemoryDisk,
        fails: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl BlockDevice for BadFlush {
        fn read_block(&self, b: u64, buf: &mut [u8; 4096]) -> Result<(), i32> {
            self.disk.read_block(b, buf)
        }
        fn write_block(&mut self, b: u64, buf: &[u8; 4096]) -> Result<(), i32> {
            self.disk.write_block(b, buf)
        }
        fn total_blocks(&self) -> u64 {
            self.disk.total_blocks()
        }
        fn flush(&mut self) -> Result<(), i32> {
            let n = self.fails.get();
            self.fails.set(n.wrapping_sub(1));
            if n == 1 { Err(-5) } else { Ok(()) }
        }
    }

    /// The recovery key may go only if the subvolume does not exist at the next
    /// mount either.
    #[test]
    fn the_recovery_key_stays_if_the_subvolume_may_exist() {
        let (v, _) = volume(&[b"one"]);
        let disk = v.unmount().unwrap();
        let mut kept = 0;
        for fails in 1..20 {
            let fails = std::rc::Rc::new(std::cell::Cell::new(fails));
            let dev = BadFlush {
                disk: disk.clone(),
                fails: fails.clone(),
            };
            let Ok(mut v) = Volume::mount(dev, false, (3000, 0)) else {
                continue;
            };
            let mut slots = LockedSlots::new();
            let key = derive_keyfile_slot_key(&[5; KEY_LEN]).unwrap();
            slots.push(LockedSlotKey::new(key), KdfParams::None, [6; 12]);
            let key = derive_recovery_slot_key(&[9; KEY_LEN]).unwrap();
            slots.push(LockedSlotKey::new(key), KdfParams::None, [7; 12]);
            let master = MasterKey::from_bytes(&[4; KEY_LEN]).unwrap();
            let made = v.crypt_create_with(b"new", &master, slots.as_slice(), 0, (0, 0));
            if made.is_ok() {
                continue;
            }
            let may_go = was_not_created(&mut v, "new");
            let mut v = Volume::mount(v.into_dev().disk, true, (4000, 0)).unwrap();
            let there = v.list_subvols().unwrap().iter().any(|s| s.name == b"new");
            assert!(!(may_go && there), "flush {}", fails.get());
            kept += usize::from(there);
        }
        assert!(kept > 0);
    }

    #[test]
    fn a_slot_with_impossible_parameters_does_not_stop_the_others() {
        let (mut v, id) = volume(&[b"one", b"two"]);
        let open = |v: &mut _, line: &[u8]| {
            let (src, _pipe) = typed(line);
            unlock_root(v, id, &src).map(|_| ())
        };
        assert_eq!(open(&mut v, b"one\n"), Ok(()));
        // (The memory of its Argon2.)
        change(&mut v, id, 1, |raw| raw[104..108].fill(0));
        assert!(open(&mut v, b"one\n").is_err());
        assert_eq!(open(&mut v, b"two\r\n"), Ok(()));
    }

    #[test]
    fn an_unknown_cipher_is_refused_before_anything_is_asked() {
        let (mut v, id) = volume(&[b"one"]);
        change(&mut v, id, 0, |raw| raw[1] = 9);
        for src in [
            UnlockSource::PassphraseFd(-1),
            UnlockSource::RecoveryFd(-1),
            UnlockSource::KeyFile("/none".into()),
        ] {
            let e = unlock_root(&mut v, id, &src).map(|_| ()).unwrap_err();
            assert!(e.contains("cipher 9"), "{e}");
        }
    }

    /// Watches the memory of a key derivation: see `Large`.
    struct Watched;

    /// What `Watched` does with buffers of 1 MiB and more in this thread.
    #[derive(Clone, Copy, PartialEq)]
    enum Large {
        /// Nothing.
        Ignored,
        /// Notes whether one was given back with something in it.
        Checked { left: bool },
        /// There is no memory for them.
        Refused,
    }

    thread_local! {
        static LARGE: std::cell::Cell<Large> = const { std::cell::Cell::new(Large::Ignored) };
    }

    unsafe impl std::alloc::GlobalAlloc for Watched {
        unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
            if l.size() >= 1 << 20 && LARGE.try_with(|c| c.get()) == Ok(Large::Refused) {
                return std::ptr::null_mut();
            }
            unsafe { std::alloc::System.alloc(l) }
        }

        unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
            if l.size() >= 1 << 20 {
                let _ = LARGE.try_with(|c| {
                    if let Large::Checked { left } = c.get() {
                        let b = unsafe { std::slice::from_raw_parts(p, l.size()) };
                        let left = left || b.iter().any(|b| *b != 0);
                        c.set(Large::Checked { left });
                    }
                });
            }
            unsafe { std::alloc::System.dealloc(p, l) }
        }
    }

    #[global_allocator]
    static WATCHED: Watched = Watched;

    fn small_cost() -> Argon2Params {
        Argon2Params {
            m_cost_kib: 2048,
            t_cost: 1,
            lanes: 1,
            salt: [7; SALT_LEN],
        }
    }

    /// ENCRYPTION 4: the slot key can be worked out from the last blocks.
    #[test]
    fn the_memory_of_a_key_derivation_is_overwritten() {
        LARGE.set(Large::Checked { left: false });
        let key = derive_passphrase_slot_key(b"passphrase", &small_cost());
        let seen = LARGE.replace(Large::Ignored);
        key.unwrap();
        assert!(seen == Large::Checked { left: false }, "blocks were left");
    }

    #[test]
    fn a_key_derivation_without_memory_is_an_error() {
        LARGE.set(Large::Refused);
        let key = derive_passphrase_slot_key(b"passphrase", &small_cost());
        LARGE.set(Large::Ignored);
        assert!(key.is_err());
    }
}
