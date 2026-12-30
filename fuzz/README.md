# NXFS fuzz targets

Coverage-guided fuzzing with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
(needs a nightly toolchain; the main crate stays pinned to stable):

```sh
cargo install cargo-fuzz
cd fuzz
cargo +nightly fuzz run mount_mutated_image -- -max_total_time=600
cargo +nightly fuzz run op_sequence -- -max_total_time=600
```

| Target | Input | Fails on |
|---|---|---|
| `mount_mutated_image` | 6-byte patches to a populated volume's nodes, commit slots and labels (checksums resealed unless bit 6 of the kind byte is set) | panic, hang, unbounded allocation in mount, fsck, read or write |
| `op_sequence` | 4-byte records: create, mkdir, write, truncate, unlink, rmdir, rename, xattr set/remove, punch/zero, remount, reclaim | any divergence from the in-memory model, or an fsck problem |

Both bodies live in `src/engine/fuzz_harness.rs` (feature `test-internals`).
The normal test suite runs them on seeded random inputs
(`fuzz_harness_tests`, `NXFS_FUZZ_HARNESS_ITERS` / `NXFS_FUZZ_HARNESS_SEED`
for longer runs), so CI covers the same code on stable. Add any crashing
input as a permanent regression test.
