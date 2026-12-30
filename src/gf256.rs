// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Galois Field GF(2^8) arithmetic kernel for Reed-Solomon RAID-Z2/Z3 multi-drive parity.
//!
//! Utilizes the irreducible polynomial `0x11D` (x^8 + x^4 + x^3 + x + 1).
//! Compatible with strict `#![no_std]`, requires zero dynamic allocations or libc.

/// Multiply two elements in GF(2^8).
#[inline(always)]
pub const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b > 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1d;
        }
        b >>= 1;
    }
    p
}

/// Compute the multiplicative inverse of `a` in GF(2^8) such that `gf_mul(a, gf_inv(a)) == 1`.
/// If `a == 0`, returns `0`.
pub const fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    // a^(2^8 - 2) = a^254 by Fermat's Little Theorem
    let mut res = 1u8;
    let mut base = a;
    let mut exp = 254u8;
    while exp > 0 {
        if exp & 1 != 0 {
            res = gf_mul(res, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    res
}

/// Divide `a` by `b` in GF(2^8). Returns 0 if `b == 0`.
#[inline(always)]
pub const fn gf_div(a: u8, b: u8) -> u8 {
    if b == 0 { 0 } else { gf_mul(a, gf_inv(b)) }
}

/// Compute generator power alpha^i with alpha = 2 in GF(2^8).
pub const fn gf_pow2(mut exp: u8) -> u8 {
    let mut res = 1u8;
    let mut base = 2u8;
    while exp > 0 {
        if exp & 1 != 0 {
            res = gf_mul(res, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gf_inversion_and_division() {
        for i in 1..=255 {
            let inv = gf_inv(i);
            assert_eq!(gf_mul(i, inv), 1, "Failed inversion for {i}");
            assert_eq!(gf_div(i, i), 1);
            assert_eq!(gf_div(0, i), 0);
        }
    }

    #[test]
    fn test_gf_pow2_properties() {
        assert_eq!(gf_pow2(0), 1);
        assert_eq!(gf_pow2(1), 2);
        assert_eq!(gf_pow2(2), 4);
        assert_eq!(gf_pow2(8), 0x1d); // 2^8 mod 0x11d = 0x1d
    }
}
