// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! Bounded seeded runs of the fuzz entry points (`fuzz_harness`), so the
//! code the cargo-fuzz targets run is exercised on stable in every test
//! run. Longer runs: `NXFS_FUZZ_HARNESS_ITERS=n` and `NXFS_FUZZ_HARNESS_SEED`,
//! or `cargo +nightly fuzz run <target>` in `fuzz/` (coverage-guided).

use alloc::vec::Vec;

use super::fuzz_harness::{mount_mutated_image, receive_fuzzed_stream, run_op_sequence};
use super::tests::Rng;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(default)
}

fn inputs(seed: u64, iters: u64, max_len: u64) -> impl Iterator<Item = Vec<u8>> {
    let mut rng = Rng(seed | 1);
    (0..iters).map(move |_| {
        let len = rng.below(max_len + 1) as usize;
        (0..len).map(|_| rng.next() as u8).collect()
    })
}

#[test]
fn fuzz_harness_mutated_images_seeded() {
    let iters = env_u64("NXFS_FUZZ_HARNESS_ITERS", 150);
    let seed = env_u64("NXFS_FUZZ_HARNESS_SEED", 0x6e78_6673_0001);
    for (i, data) in inputs(seed, iters, 6 * 6).enumerate() {
        std::println!("image input {i}: {data:02x?}");
        mount_mutated_image(&data);
    }
}

#[test]
fn fuzz_harness_op_sequences_seeded() {
    let iters = env_u64("NXFS_FUZZ_HARNESS_ITERS", 60);
    let seed = env_u64("NXFS_FUZZ_HARNESS_SEED", 0x6e78_6673_0002);
    for (i, data) in inputs(seed, iters, 4 * 96).enumerate() {
        std::println!("op input {i}: {} bytes", data.len());
        run_op_sequence(&data);
    }
}

#[test]
fn fuzz_harness_receive_streams_seeded() {
    let iters = env_u64("NXFS_FUZZ_HARNESS_ITERS", 80);
    let seed = env_u64("NXFS_FUZZ_HARNESS_SEED", 0x6e78_6673_0003);
    for (i, data) in inputs(seed, iters, 128).enumerate() {
        std::println!("receive input {i}: {} bytes", data.len());
        receive_fuzzed_stream(&data);
    }
}
