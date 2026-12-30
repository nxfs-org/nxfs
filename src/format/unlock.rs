// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// What a user gives to unlock a subvolume: the cost of a passphrase
// (ENCRYPTION 3 and 4) and the recovery key on paper (ENCRYPTION 3). Argon2
// itself is not here.

use super::items::crypt::{Argon2Params, Argon2ParamsMut};
use super::{Result, must};
use alloc::string::String;
use alloc::vec::Vec;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

/// What Argon2id is asked to spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Argon2Cost {
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

pub const MAX_PASSES: u32 = 16;
pub const MAX_LANES: u32 = 16;
/// 4 GiB.
pub const MAX_MEMORY_KIB: u32 = 4 << 20;
/// The least memory of a new slot, 64 MiB.
pub const MIN_NEW_MEMORY_KIB: u32 = 64 << 10;
/// What a new slot has, if nothing else is asked for.
pub const NORMAL_COST: Argon2Cost = Argon2Cost {
    memory_kib: 256 << 10,
    passes: 3,
    lanes: 1,
};

impl Argon2Cost {
    /// Of a slot. An error means: this slot unlocks nothing, and nothing was
    /// computed for it. The others may still work.
    pub fn of(p: &Argon2Params<'_>) -> Result<Self> {
        let cost = Argon2Cost {
            memory_kib: p.memory_kib(),
            passes: p.passes(),
            lanes: p.lanes(),
        };
        cost.check()?;
        Ok(cost)
    }

    fn check(&self) -> Result<()> {
        must((1..=MAX_PASSES).contains(&self.passes), "Argon2: passes")?;
        must((1..=MAX_LANES).contains(&self.lanes), "Argon2: lanes")?;
        must(
            (8 * self.lanes..=MAX_MEMORY_KIB).contains(&self.memory_kib),
            "Argon2: memory",
        )
    }

    /// More than four times the normal cost, in memory or in work (memory
    /// times passes): the tool asks before it begins.
    pub fn is_unusual(&self) -> bool {
        let work = |c: &Self| u64::from(c.memory_kib) * u64::from(c.passes);
        self.memory_kib > 4 * NORMAL_COST.memory_kib || work(self) > 4 * work(&NORMAL_COST)
    }
}

/// The parameters of a new passphrase slot. `None`: outside the limits, or too
/// little memory for a new one.
pub fn new_argon2_params(cost: &Argon2Cost, salt: [u8; 32]) -> Option<Vec<u8>> {
    if cost.check().is_err() || cost.memory_kib < MIN_NEW_MEMORY_KIB {
        return None;
    }
    let mut v = Argon2Params::blank();
    Argon2ParamsMut::over(&mut v)
        .ok()?
        .set_memory_kib(cost.memory_kib)
        .set_passes(cost.passes)
        .set_lanes(cost.lanes)
        .set_salt(salt);
    Some(v)
}

/// Letters of a recovery key on paper: 11 groups of 5.
pub const PAPER_LETTERS: usize = 55;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Why a text is no recovery key. It never repeats what was typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaperError {
    /// A letter that is never used. The number counts the letters before it.
    Letter(usize),
    /// Not 55 letters, but so many.
    Length(usize),
    /// The last letter has bits that are never set.
    LastBits,
    /// All letters are possible, but the check bytes are others.
    Check,
}

impl core::fmt::Display for PaperError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PaperError::Letter(before) => write!(
                f,
                "recovery key: character {} is none that a recovery key has",
                before + 1
            ),
            PaperError::Length(n) => {
                write!(f, "recovery key: {n} characters instead of {PAPER_LETTERS}")
            }
            PaperError::LastBits => {
                write!(
                    f,
                    "recovery key: mistyped, its last character is impossible"
                )
            }
            PaperError::Check => write!(f, "recovery key: mistyped, its check bytes are wrong"),
        }
    }
}

fn check_bytes(key: &[u8; 32]) -> [u8; 2] {
    let d = Sha256::digest(key);
    [d[0], d[1]]
}

/// The recovery key as it is written on paper. This form never changes.
pub fn recovery_key_to_text(key: &[u8; 32]) -> Zeroizing<String> {
    // With its full size from the beginning: a string that grows leaves copies
    // of the key in memory.
    let mut text = Zeroizing::new(String::with_capacity(PAPER_LETTERS + 10));
    let check = check_bytes(key);
    let (mut bits, mut have, mut letters) = (0u32, 0, 0);
    // The last byte has only the zeros that fill the last letter; what is left
    // of it is not written.
    for &byte in key.iter().chain(&check).chain(&[0]) {
        bits = bits << 8 | u32::from(byte);
        have += 8;
        while have >= 5 && letters < PAPER_LETTERS {
            have -= 5;
            if letters > 0 && letters % 5 == 0 {
                text.push('-');
            }
            text.push(ALPHABET[(bits >> have) as usize % 32].into());
            letters += 1;
        }
    }
    text
}

/// Reads what somebody typed from paper into `key`, which stays with the
/// caller, so that no copy is left. After an error it is all 0.
pub fn recovery_key_from_text(
    text: &str,
    key: &mut [u8; 32],
) -> core::result::Result<(), PaperError> {
    let r = read_paper(text, key);
    if r.is_err() {
        key.zeroize();
    }
    r
}

fn read_paper(text: &str, key: &mut [u8; 32]) -> core::result::Result<(), PaperError> {
    let mut check = [0; 2];
    let (mut bits, mut have, mut letters) = (0u32, 0, 0);
    let mut places = key.iter_mut().chain(&mut check);
    for c in text.chars().filter(|&c| c != '-' && !c.is_whitespace()) {
        let value = letter_value(c).ok_or(PaperError::Letter(letters))?;
        letters += 1;
        bits = bits << 5 | value;
        have += 5;
        if have >= 8 {
            have -= 8;
            // (Letters behind the last one are only counted.)
            if let Some(b) = places.next() {
                *b = (bits >> have) as u8;
            }
        }
    }
    if letters != PAPER_LETTERS {
        return Err(PaperError::Length(letters));
    }
    // 55 letters are 275 bits; the last 3 say nothing.
    if bits % 8 != 0 {
        return Err(PaperError::LastBits);
    }
    if check != check_bytes(key) {
        return Err(PaperError::Check);
    }
    Ok(())
}

fn letter_value(c: char) -> Option<u32> {
    let c = match c.to_ascii_uppercase() {
        'O' => '0',
        'I' | 'L' => '1',
        c => c,
    };
    (0..)
        .zip(ALPHABET)
        .find(|l| char::from(*l.1) == c)
        .map(|l| l.0)
}
