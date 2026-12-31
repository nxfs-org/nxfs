// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Sorting on a small stack.
//!
//! The sorts of the standard library recurse: with many items they take several KiB of
//! the stack, and a kernel thread has 16 KiB in all. The functions here take the same
//! few bytes for any number of items. Code that can run in the kernel module uses only
//! these; the build of the module refuses an object that has another sort in it.

/// Sort `v`. Equal items may change places.
pub(crate) fn sort<T: Ord>(v: &mut [T]) {
    sort_by(v, |a, b| a < b);
}

/// Sort `v` by `key`. Items with equal keys may change places.
pub(crate) fn sort_by_key<T, K: Ord>(v: &mut [T], key: impl Fn(&T) -> K) {
    sort_by(v, |a, b| key(a) < key(b));
}

/// Sort `v` by the order `less`: a heap sort, without recursion and without a buffer.
/// What is in order already takes one pass.
pub(crate) fn sort_by<T>(v: &mut [T], less: impl Fn(&T, &T) -> bool) {
    if v.windows(2).all(|w| !less(&w[1], &w[0])) {
        return;
    }
    let n = v.len();
    for top in (0..n / 2).rev() {
        sift_down(v, top, n, &less);
    }
    for end in (1..n).rev() {
        v.swap(0, end);
        sift_down(v, 0, end, &less);
    }
}

/// Item `at` of the heap `v[..end]` may be smaller than those below it: move it down.
fn sift_down<T>(v: &mut [T], mut at: usize, end: usize, less: &impl Fn(&T, &T) -> bool) {
    loop {
        let mut child = 2 * at + 1;
        if child >= end {
            return;
        }
        if child + 1 < end && less(&v[child], &v[child + 1]) {
            child += 1;
        }
        if !less(&v[at], &v[child]) {
            return;
        }
        v.swap(at, child);
        at = child;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// A few sizes around the powers of two, with many and with few different values.
    #[test]
    fn it_sorts_like_the_standard_library() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for n in (0..70).chain([127, 128, 129, 1000, 4097]) {
            for values in [2, 10, u64::MAX] {
                let v: Vec<(u64, u32)> = (0..n).map(|i| (next() % values, i)).collect();
                let mut want = v.clone();
                want.sort_unstable();
                let mut got = v.clone();
                sort(&mut got);
                assert_eq!(got, want, "{n} items of {values} values");
                sort(&mut got);
                assert_eq!(got, want, "in order already");
                got.reverse();
                sort(&mut got);
                assert_eq!(got, want, "in the opposite order");

                let mut down = v;
                sort_by_key(&mut down, |x| core::cmp::Reverse(*x));
                want.reverse();
                assert_eq!(down, want, "by key");
            }
        }
    }
}
