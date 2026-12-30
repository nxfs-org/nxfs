// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// Offsets are written once: `layout!` makes from one list the reader, the
// writer and the table that a test compares with the text of the format.

use super::{get_u16, get_u32, get_u64, put_u16, put_u32, put_u64};

/// One line of a layout table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldInfo {
    pub off: usize,
    pub size: usize,
    pub name: &'static str,
}

/// Something of a fixed size that stands in a structure.
pub trait Field: Sized {
    const SIZE: usize;
    fn get(b: &[u8], off: usize) -> Self;
    fn put(self, b: &mut [u8], off: usize);
}

impl Field for u8 {
    const SIZE: usize = 1;
    fn get(b: &[u8], off: usize) -> Self {
        b[off]
    }
    fn put(self, b: &mut [u8], off: usize) {
        b[off] = self;
    }
}

macro_rules! number {
    ($ty:ty, $size:expr, $get:ident, $put:ident) => {
        impl Field for $ty {
            const SIZE: usize = $size;
            fn get(b: &[u8], off: usize) -> Self {
                $get(b, off) as $ty
            }
            fn put(self, b: &mut [u8], off: usize) {
                $put(b, off, self as _);
            }
        }
    };
}
number!(u16, 2, get_u16, put_u16);
number!(u32, 4, get_u32, put_u32);
number!(u64, 8, get_u64, put_u64);
number!(i64, 8, get_u64, put_u64);

impl<const N: usize> Field for [u8; N] {
    const SIZE: usize = N;
    fn get(b: &[u8], off: usize) -> Self {
        let mut a = [0; N];
        a.copy_from_slice(&b[off..off + N]);
        a
    }
    fn put(self, b: &mut [u8], off: usize) {
        b[off..off + N].copy_from_slice(&self);
    }
}

macro_rules! row {
    ($ty:ty) => {
        impl<const N: usize> Field for [$ty; N] {
            const SIZE: usize = N * <$ty as Field>::SIZE;
            fn get(b: &[u8], off: usize) -> Self {
                core::array::from_fn(|i| <$ty>::get(b, off + i * <$ty as Field>::SIZE))
            }
            fn put(self, b: &mut [u8], off: usize) {
                for (i, v) in self.into_iter().enumerate() {
                    v.put(b, off + i * <$ty as Field>::SIZE);
                }
            }
        }
    };
}
row!(u32);
row!(u64);
row!(Time);

/// Seconds (signed) and nanoseconds, 12 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Time {
    pub seconds: i64,
    pub nanos: u32,
}

impl Field for Time {
    const SIZE: usize = 12;
    fn get(b: &[u8], off: usize) -> Self {
        Time {
            seconds: i64::get(b, off),
            nanos: u32::get(b, off + 8),
        }
    }
    fn put(self, b: &mut [u8], off: usize) {
        self.seconds.put(b, off);
        self.nanos.put(b, off + 8);
    }
}

/// A structure with fixed places.
///
/// `Ref` reads, `Mut` changes single fields and leaves every other byte as
/// it is (COMPATIBILITY 4, rule 3). There is no way to turn a `Ref` into new
/// bytes: whoever writes an existing structure must have its old bytes. Both
/// can only be made from bytes that are long enough, so no access can panic.
macro_rules! layout {
    (
        $(#[$doc:meta])*
        $Ref:ident, $Mut:ident, $FIELDS:ident, len $len:expr;
        $( $off:literal $get:ident $set:ident : $ty:ty; )*
    ) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug)]
        pub struct $Ref<'a>(&'a [u8]);

        /// Changes single fields and leaves all other bytes as they are.
        #[derive(Debug)]
        pub struct $Mut<'a>(&'a mut [u8]);

        /// Off, size and name of each field, as in the text.
        pub const $FIELDS: &[$crate::format::fields::FieldInfo] = &[
            $( $crate::format::fields::FieldInfo {
                off: $off,
                size: <$ty as $crate::format::fields::Field>::SIZE,
                name: stringify!($get),
            }, )*
        ];

        #[allow(dead_code)]
        impl<'a> $Ref<'a> {
            /// Length of the first version. A longer one is accepted.
            pub const LEN: usize = $len;

            /// Only the length is looked at here.
            pub(crate) fn over(b: &'a [u8]) -> $crate::format::Result<Self> {
                if b.len() < $len {
                    return Err($crate::format::FormatError::Damaged(concat!(
                        stringify!($Ref), ": too short")));
                }
                Ok(Self(b))
            }
            /// All bytes, also those that this version does not know.
            pub fn bytes(&self) -> &'a [u8] {
                self.0
            }
            /// For something that did not exist before: every field 0.
            pub fn blank() -> alloc::vec::Vec<u8> {
                alloc::vec![0; $len]
            }
            $( pub fn $get(&self) -> $ty {
                <$ty as $crate::format::fields::Field>::get(self.0, $off)
            } )*
        }

        #[allow(dead_code)]
        impl<'a> $Mut<'a> {
            pub(crate) fn over(b: &'a mut [u8]) -> $crate::format::Result<Self> {
                $Ref::over(b)?;
                Ok(Self(b))
            }
            pub fn as_ref(&self) -> $Ref<'_> {
                $Ref(self.0)
            }
            $( pub fn $set(&mut self, v: $ty) -> &mut Self {
                $crate::format::fields::Field::put(v, self.0, $off);
                self
            } )*
        }

        // Fields lie inside, in order, and do not overlap: checked by the
        // compiler, for every structure.
        const _: () = {
            let f = $FIELDS;
            let mut i = 0;
            let mut end = 0;
            while i < f.len() {
                assert!(f[i].off >= end);
                end = f[i].off + f[i].size;
                i += 1;
            }
            assert!(end <= $len);
        };
    };
}
pub(crate) use layout;
