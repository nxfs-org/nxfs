// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Patched images must never panic, hang or allocate unboundedly on mount,
//! fsck, read and write (`nxfs::engine::fuzz_harness::mount_mutated_image`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    nxfs::engine::fuzz_harness::mount_mutated_image(data);
});
