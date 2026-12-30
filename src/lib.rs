// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

// no_std exactly on bare metal and UEFI; every hosted target gets std
// (`FileDisk` additionally needs `unix`).
#![cfg_attr(all(not(test), any(target_os = "none", target_os = "uefi")), no_std)]

//! NXFS: a copy-on-write B-tree filesystem engine (`engine`), block
//! devices (`storage`), LZ4 (`lz4`) and GF(2^8) arithmetic for RAID-Z
//! parity (`gf256`).

extern crate alloc;

pub mod engine;
pub mod error;
pub mod format;
pub mod gf256;
pub mod lz4;
pub mod storage;

pub use engine::fs::{InodeRef, Volume};
pub use error::{NxfsError, Result};
pub use storage::{BLOCK_SIZE, BlockDevice, MemoryDisk};
