// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Call sequences must match the in-memory model and keep fsck clean, across
//! remounts (`nxfs::engine::fuzz_harness::run_op_sequence`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    nxfs::engine::fuzz_harness::run_op_sequence(data);
});
