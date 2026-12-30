// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// The recovery key on paper and the cost of a passphrase. The texts of the
// keys were computed with hashlib in Python, not with the code that is tested.

use super::items::crypt::*;
use super::unlock::*;
use super::*;

const FROM_96: &str = "C1GP4-RV4CN-K6ET3-9D9NP-RVBED-XR72W-KKEHT-QCXVR-F5X7P-Z3XFS-ZMV38";
const ALL_0: &str = "00000-00000-00000-00000-00000-00000-00000-00000-00000-00000-06CT0";
const ALL_FF: &str = "ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZZZZZ-ZTZ5G";
const FROM_1: &str = "04106-1050R-3GG28-A1C60-T3GF2-08H44-RM2MB-1E60S-38DHR-78Y3W-GAW88";

fn read(text: &str) -> core::result::Result<[u8; 32], PaperError> {
    let mut key = [0xee; 32];
    let r = recovery_key_from_text(text, &mut key);
    if r.is_err() {
        assert_eq!(key, [0; 32], "a part of the key is left");
    }
    r.map(|()| key)
}

fn keys() -> [([u8; 32], &'static str); 4] {
    [
        (core::array::from_fn(|i| 96 + i as u8), FROM_96),
        ([0; 32], ALL_0),
        ([0xff; 32], ALL_FF),
        (core::array::from_fn(|i| 1 + i as u8), FROM_1),
    ]
}

#[test]
fn a_recovery_key_on_paper() {
    for (key, text) in keys() {
        let written = recovery_key_to_text(&key);
        assert_eq!(*written, text);
        // It never grew, so no copy of it was left behind.
        assert_eq!(written.capacity(), text.len());
        assert_eq!(read(text), Ok(key));
    }
}

#[test]
fn how_a_recovery_key_may_be_typed() {
    let (key, text) = keys()[0];
    let spaced = text.replace('-', " \t");
    for other in [
        text.to_lowercase(),
        text.replace('-', ""),
        alloc::format!("\n--{spaced}\r\n"),
        text.replace('-', "\u{a0}\u{2003}\u{b}"),
    ] {
        assert_eq!(read(&other), Ok(key), "{other:?}");
    }
    let (key, text) = keys()[3];
    assert!(text.contains('0') && text.contains('1'));
    for (zero, one) in [("O", "I"), ("o", "l"), ("0", "L"), ("O", "i")] {
        let other = text.replace('0', zero).replace('1', one);
        assert_eq!(read(&other), Ok(key), "{other}");
    }
}

#[test]
fn a_mistyped_recovery_key_says_why() {
    let text = FROM_96;
    // U is no letter of the key, and there is no other dash.
    for bad in ["U", "u", "_", "\u{2013}", "\u{e9}", "\0", "\u{131}"] {
        let other = text.replacen('-', bad, 1);
        assert_eq!(read(&other), Err(PaperError::Letter(5)), "{bad:?}");
    }
    let bare = text.replace('-', "");
    assert_eq!(read(""), Err(PaperError::Length(0)));
    assert_eq!(read(&bare[..54]), Err(PaperError::Length(54)));
    assert_eq!(read(&(bare.clone() + "0")), Err(PaperError::Length(56)));
    assert_eq!(read(&bare.repeat(9)), Err(PaperError::Length(495)));
    // The last letter has two bits of the key. The other three are 0.
    let head = &bare[..54];
    for (last, bits) in "0123456789ABCDEFGHJKMNPQRSTVWXYZ".chars().zip(0..32) {
        let want = match bits {
            8 => Ok(keys()[0].0),
            b if b % 8 != 0 => Err(PaperError::LastBits),
            _ => Err(PaperError::Check),
        };
        assert_eq!(read(&alloc::format!("{head}{last}")), want, "{last}");
    }
    // Every single wrong letter is found in these keys, and two that changed
    // their places.
    for (_, text) in keys() {
        let bare: Vec<char> = text.chars().filter(|&c| c != '-').collect();
        for at in 0..54 {
            let mut other = bare.clone();
            other[at] = if bare[at] == '7' { '8' } else { '7' };
            let other: String = other.iter().collect();
            assert_eq!(read(&other), Err(PaperError::Check), "{at}");
            let mut other = bare.clone();
            other.swap(at, at + 1);
            if other != bare {
                assert!(read(&other.iter().collect::<String>()).is_err(), "{at}");
            }
        }
    }
    // The messages do not repeat what was typed.
    for e in [
        PaperError::Letter(5),
        PaperError::Length(54),
        PaperError::LastBits,
        PaperError::Check,
    ] {
        assert!(alloc::format!("{e}").starts_with("recovery key: "));
    }
    assert!(alloc::format!("{}", PaperError::Letter(5)).contains("character 6 "));
}

#[test]
fn random_recovery_keys() {
    let mut random = random();
    for _ in 0..2_000 {
        let key: [u8; 32] = core::array::from_fn(|_| random() as u8);
        let text = recovery_key_to_text(&key);
        assert_eq!(text.len(), 65);
        assert!(text.split('-').all(|g| g.len() == 5));
        assert_eq!(read(&text), Ok(key));
        // Whatever somebody types.
        let any: String = (0..random() % 80)
            .map(|_| char::from_u32(random() as u32 % 0x250).unwrap_or('-'))
            .collect();
        assert!(read(&any).is_err());
    }
}

pub(super) fn random() -> impl FnMut() -> usize {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 11) as usize
    }
}

fn params(memory_kib: u32, passes: u32, lanes: u32) -> Vec<u8> {
    let mut v = Argon2Params::blank();
    Argon2ParamsMut::over(&mut v)
        .unwrap()
        .set_memory_kib(memory_kib)
        .set_passes(passes)
        .set_lanes(lanes);
    v
}

#[test]
fn limits_of_a_passphrase() {
    let right = |m, p, l| {
        let v = params(m, p, l);
        match Argon2Cost::of(&Argon2Params::over(&v).unwrap()) {
            Ok(c) => {
                assert_eq!((c.memory_kib, c.passes, c.lanes), (m, p, l));
                true
            }
            Err(FormatError::Damaged(_)) => false,
            Err(e) => panic!("{e}"),
        }
    };
    let most = 4 * 1024 * 1024;
    assert!(right(8, 1, 1) && right(most, 16, 16));
    assert!(!right(8, 0, 1) && !right(most, 17, 1) && !right(most, u32::MAX, 1));
    assert!(!right(8, 1, 0) && !right(most, 1, 17) && !right(most, 1, u32::MAX));
    assert!(!right(7, 1, 1) && !right(0, 1, 1));
    assert!(right(128, 1, 16) && !right(127, 1, 16));
    assert!(!right(most + 1, 1, 1) && !right(u32::MAX, 1, 1));

    // A slot with such parameters is no damage of its item: it only opens
    // nothing (ENCRYPTION 4).
    let mut slot = KeySlotRef::blank();
    KeySlotMut::over(&mut slot)
        .unwrap()
        .set_version(CRYPT_VERSION)
        .set_kind(SLOT_PASSPHRASE)
        .set_fixed_len(104)
        .set_params_len(44);
    slot.extend(params(u32::MAX, 3, 1));
    let s = KeySlotRef::parse(1, &slot).unwrap().unwrap();
    assert!(Argon2Cost::of(&Argon2Params::over(s.params()).unwrap()).is_err());
}

#[test]
fn when_the_tool_asks_first() {
    let cost = |memory_mib: u32, passes| Argon2Cost {
        memory_kib: memory_mib << 10,
        passes,
        lanes: 1,
    };
    assert_eq!(NORMAL_COST, cost(256, 3));
    for (c, asks) in [
        (NORMAL_COST, false),
        (cost(1024, 3), false),
        (cost(256, 12), false),
        (cost(256, 13), true),
        (cost(1025, 1), true),
        (cost(1024, 4), true),
        (cost(4096, 16), true),
    ] {
        assert_eq!(c.is_unusual(), asks, "{c:?}");
    }
}

#[test]
fn a_new_passphrase() {
    let new = |memory_kib, passes, lanes| {
        let cost = Argon2Cost {
            memory_kib,
            passes,
            lanes,
        };
        new_argon2_params(&cost, [5; 32])
    };
    let v = new(64 << 10, 3, 1).unwrap();
    // In the order of ENCRYPTION 3.
    let mut want = vec![0, 0, 1, 0, 3, 0, 0, 0, 1, 0, 0, 0];
    want.extend([5; 32]);
    assert_eq!(v, want);
    assert!(new_argon2_params(&NORMAL_COST, [0; 32]).is_some());
    // An old slot may have less, a new one not.
    assert!(new((64 << 10) - 1, 3, 1).is_none());
    assert!(new(64 << 10, 17, 1).is_none() && new(64 << 10, 3, 0).is_none());
}
