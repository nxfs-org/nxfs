// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Fallible heap allocation helpers for `no_std + alloc` read paths.
//!
//! Uses only stable Rust allocation primitives (`alloc::alloc::alloc`,
//! `alloc::alloc::alloc_zeroed`, `Vec::try_reserve*`) so out-of-memory
//! conditions propagate as [`NxfsError::NoMem`] instead of invoking the
//! global alloc error handler / aborting.
//!
//! A lack of memory says nothing about what is on the disk. Every failed
//! allocation, and every device call that fails with `ENOMEM`, is therefore
//! counted here ([`no_mem`], [`Noted`]): code that judges what it read (repair,
//! resilver, scrub, fsck) can see that one happened in between, even if some
//! layer took it for damage, and then does not judge (`Store::enough_memory`).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;

use super::format::BLOCK;
use crate::error::{NxfsError, Result};

mod count {
    #[cfg(not(test))]
    use core::sync::atomic::{AtomicUsize, Ordering};

    // One for all volumes: a lack of memory met for another volume can only make
    // a run fail that would have been right, and it can be tried again.
    #[cfg(not(test))]
    static FAILURES: AtomicUsize = AtomicUsize::new(0);

    // In tests per thread: many of them make allocations fail, side by side.
    #[cfg(test)]
    std::thread_local! {
        static FAILURES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
        /// Allocations before the first one that fails, and how many do.
        static FAIL_IN: core::cell::Cell<(usize, usize)> = const { core::cell::Cell::new((0, 0)) };
    }

    pub(super) fn add() {
        #[cfg(not(test))]
        FAILURES.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        FAILURES.with(|c| c.set(c.get() + 1));
    }

    pub(super) fn get() -> usize {
        #[cfg(not(test))]
        return FAILURES.load(Ordering::Relaxed);
        #[cfg(test)]
        FAILURES.with(core::cell::Cell::get)
    }

    #[cfg(test)]
    pub(super) fn fail_in(n: usize, times: usize) -> usize {
        let new = n.checked_sub(1).map_or((0, 0), |before| (before, times));
        match FAIL_IN.with(|c| c.replace(new)) {
            (before, times) if before > 0 && times > 0 => before + 1,
            _ => 0,
        }
    }

    #[cfg(test)]
    pub(super) fn refused() -> bool {
        FAIL_IN.with(|c| match c.get() {
            (_, 0) => false,
            (0, times) => {
                c.set((0, times - 1));
                true
            }
            (before, times) => {
                c.set((before - 1, times));
                false
            }
        })
    }
}

/// Tests: the `n`-th allocation from now on fails, and those after it until
/// `times` have (`n` 0: none). Returns how many were left to the first one of the
/// last such call, 0 if it was reached.
#[cfg(test)]
pub(crate) fn test_fail_allocations(n: usize, times: usize) -> usize {
    count::fail_in(n, times)
}

#[cfg(test)]
pub(super) fn refused() -> bool {
    count::refused()
}

#[cfg(not(test))]
#[inline(always)]
pub(super) fn refused() -> bool {
    false
}

/// An allocation failed: count it. All such errors of the engine are made here
/// (send streams have their own).
#[cold]
pub(crate) fn no_mem() -> NxfsError {
    count::add();
    NxfsError::NoMem
}

/// How often memory was missing so far. Only a change means something.
pub(crate) fn no_mem_count() -> usize {
    count::get()
}

/// Result of a device call.
pub(crate) trait Noted {
    /// Count the call if it failed only for lack of memory.
    fn noted(self) -> Self;
}

impl<T> Noted for core::result::Result<T, i32> {
    #[inline]
    fn noted(self) -> Self {
        if let Err(crate::storage::ENOMEM) = self {
            no_mem();
        }
        self
    }
}

/// What a failed call of a device means: also there memory can be short.
pub(crate) fn device_error(errno: i32) -> NxfsError {
    if errno == crate::storage::ENOMEM {
        no_mem()
    } else {
        NxfsError::Io
    }
}

/// `r`, with an error as `None` as `Result::ok` does. But `NoMem` stays an
/// error: it is no property of what was read.
#[inline]
pub(crate) fn but_no_mem<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(NxfsError::NoMem) => Err(NxfsError::NoMem),
        Err(_) => Ok(None),
    }
}

/// Whether what was read is damaged, going by the error of its decoder.
#[inline]
pub(crate) fn is_damaged<T>(r: Result<T>) -> Result<bool> {
    Ok(but_no_mem(r)?.is_none())
}

/// `but_no_mem` for a device call.
#[inline]
pub(crate) fn but_no_mem_dev<T>(r: core::result::Result<T, i32>) -> Result<Option<T>> {
    match r.noted() {
        Ok(v) => Ok(Some(v)),
        Err(crate::storage::ENOMEM) => Err(NxfsError::NoMem),
        Err(_) => Ok(None),
    }
}

/// Fallible `Box::new`: allocates on the global heap and returns
/// [`NxfsError::NoMem`] instead of aborting on allocation failure.
#[inline(always)]
pub(crate) fn try_box<T>(val: T) -> Result<Box<T>> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return Ok(Box::new(val));
    }
    if refused() {
        return Err(no_mem());
    }
    // SAFETY: `layout` has non-zero size and matches `T`.
    let ptr = unsafe { alloc::alloc::alloc(layout) }.cast::<T>();
    if ptr.is_null() {
        return Err(no_mem());
    }
    // SAFETY: `ptr` is non-null, aligned for `T`, and came from the global
    // allocator with `Layout::new::<T>()`, matching `Box::from_raw`.
    unsafe {
        ptr.write(val);
        Ok(Box::from_raw(ptr))
    }
}

/// Fallible allocation of one zeroed 4 KiB block without a stack temporary.
pub(crate) fn try_boxed_zero_block() -> Result<Box<[u8; BLOCK]>> {
    if refused() {
        return Err(no_mem());
    }
    alloc_zero_block().ok_or_else(no_mem)
}

pub(crate) fn alloc_zero_block() -> Option<Box<[u8; BLOCK]>> {
    let layout = Layout::new::<[u8; BLOCK]>();
    // SAFETY: `BLOCK == 4096 > 0`.
    let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) }.cast::<[u8; BLOCK]>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is zero-initialized, aligned, and came from the global
    // allocator with `Layout::new::<[u8; BLOCK]>()`.
    Some(unsafe { Box::from_raw(ptr) })
}

/// Fallible `Vec::with_capacity` returning [`NxfsError::NoMem`] on OOM.
pub(crate) fn try_vec_with_capacity<T>(cap: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    if cap > 0 {
        if refused() {
            return Err(no_mem());
        }
        v.try_reserve_exact(cap).map_err(|_| no_mem())?;
    }
    Ok(v)
}

/// Fallible `slice::to_vec` returning [`NxfsError::NoMem`] on OOM.
pub(crate) fn try_vec_from_slice<T: Copy>(src: &[T]) -> Result<Vec<T>> {
    let mut v = try_vec_with_capacity(src.len())?;
    v.extend_from_slice(src);
    Ok(v)
}

/// A copy for a cache, which can do without: a failure is not counted.
pub(crate) fn optional_copy(src: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    if refused() || v.try_reserve_exact(src.len()).is_err() {
        return None;
    }
    v.extend_from_slice(src);
    Some(v)
}

/// Fallible `vec![0u8; len]` returning [`NxfsError::NoMem`] on OOM.
pub(crate) fn try_vec_zeroed(len: usize) -> Result<Vec<u8>> {
    let mut v = try_vec_with_capacity(len)?;
    v.resize(len, 0);
    Ok(v)
}

/// Fallible `Vec::push` returning [`NxfsError::NoMem`] on OOM.
pub(crate) fn try_push<T>(v: &mut Vec<T>, val: T) -> Result<()> {
    if v.len() == v.capacity() {
        if refused() {
            return Err(no_mem());
        }
        v.try_reserve(1).map_err(|_| no_mem())?;
    }
    v.push(val);
    Ok(())
}
