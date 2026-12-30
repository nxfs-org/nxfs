# Supported platforms

The engine is a single Rust library that requires only memory and a device that reads and writes 4 KiB blocks.
It can be used through a FUSE program on Linux, a kernel module, or custom integration code.

## 1. Status

| Platform | Engine | Interface | Testing |
|---|---|---|---|
| **Linux on x86-64** | yes | FUSE (supported) | complete test suite, see [`TESTING.md`](TESTING.md) |
| **Linux on 64-bit ARM** | yes | FUSE | under emulation only, see section 3 |
| **Linux kernel, x86-64** | yes | kernel module (preview) | in virtual machines, Linux 7.0 only |
| **Bare metal: x86-64, 64-bit ARM and RISC-V** | yes | library | built for each release, in debug and release mode |
| **UEFI, x86-64** | yes | library, or the boot reader | built for each release |
| 32-bit systems | untested | | |
| Big-endian processors | untested | | |
| macOS, Windows, BSD | untested | no mount program available | |

**The on-disk format is identical on all platforms.** All integers are little-endian, and blocks are always
4 KiB regardless of the memory page size. A drive written on a PC can be read on an ARM board.

## 2. x86-64

All 64-bit processors are supported. SSE4.2, available since about 2008, is detected automatically and used for
checksums.

FUSE requires `fusermount3` and Linux 5.10 or newer, because older kernels contain known FUSE defects.

## 3. ARM

```bash
rustup target add aarch64-unknown-linux-musl
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build --release --features fuse --target aarch64-unknown-linux-musl
```

This produces a single static binary for all 64-bit ARM Linux systems. On an ARM computer, the regular `cargo install`
is sufficient. The checksum instructions of the processor are used if available (standard since ARMv8.1).

ARM support has been tested under emulation with Linux 7.0, using memory pages of 4 KiB and 64 KiB. The tests covered
creating and mounting a volume; copying, modifying, renaming and deleting files; a snapshot; `-o writeback`; remounting
with a full comparison of all data; and `fsck`. The same tests were run on a RAID-Z pool, including the replacement of a
drive. Volumes, including an encrypted one, were exchanged in both directions between ARM and x86-64. Testing on
physical ARM hardware is pending.

The library tests were also run under emulation: 1,464 passed, and 21 are run only on request. The emulator does not
report locked memory pages, so locking of encryption keys in memory could not be verified. On ARM, a call requires up
to 680 bytes more stack than on x86-64, and at most 10,480 bytes for file and directory operations. Test reports from a Raspberry Pi or a
similar board are welcome ([`TESTING.md`](TESTING.md) 5).

The kernel module requires 4 KiB memory pages and has only been built for x86-64.

## 4. Bare metal and custom operating systems

```bash
cargo build --lib --no-default-features --target x86_64-unknown-none
cargo build --lib --no-default-features --target aarch64-unknown-none
cargo build --lib --no-default-features --target riscv64gc-unknown-none-elf
cargo build --lib --no-default-features --target x86_64-unknown-uefi
```

A project that uses the crate on x86-64 without an operating system or under UEFI has to set two compiler flags in its own
`.cargo/config.toml`. Cargo does not take them from a dependency, and without them the
encryption crates `aes` and `polyval` do not compile:

```toml
[target.x86_64-unknown-none]
rustflags = ["--cfg", "aes_force_soft", "--cfg", "polyval_force_soft"]

[target.x86_64-unknown-uefi]
rustflags = ["--cfg", "aes_force_soft", "--cfg", "polyval_force_soft"]
```

The integration must provide the following ([`API.md`](API.md) 2 contains the details):

| Requirement | Description |
|---|---|
| Memory | a global allocator. If an allocation fails, the call returns `NoMem` and the volume remains intact |
| Device | an implementation of the trait `BlockDevice`: read, write, size, and a reliable `flush` |
| Time | set by the caller; the engine has no clock |
| Random numbers | required for new volumes, subvolumes and keys |
| Synchronisation | one call at a time. Parallel readers require the feature `shared-reads` and the standard library |
| Access control | the engine stores owner, mode and ACLs; enforcement is the caller's responsibility |
| Stack | 16 KiB is sufficient for file and directory operations in an optimised build. Mounting for writing, check and repair can require more. `src/engine/stack_budget_tests.rs` contains the measured values |

Two measures improve performance:

- **Checksum acceleration.** Without an operating system the engine cannot detect processor features and uses lookup
  tables. Build with `-C target-feature=+sse4.2` (x86-64) or `+crc` (ARM), or enable the feature `extern-crc32c` and
  provide the function yourself.
- **Multi-block transfers.** Implement `read_blocks` and `write_blocks` in addition to the single-block methods.

**Durability depends on the device driver.** When `flush` returns, all preceding writes must be on stable storage. A
driver that reports completion too early causes data loss with any filesystem.

### Boot loaders

`nxfs::engine::boot::BootVolume` opens a volume, locates a file and reads it. It performs no allocation, never writes, and
uses a work area of about 144 KiB provided by the caller. It supports single-device volumes ([`API.md`](API.md) 12). For
volumes created with `nxfs mkfs … --basic`, the first subvolume is guaranteed to remain readable by this reader, even
after later versions have written to it.

[`v1/FORMAT.md`](v1/FORMAT.md) is sufficient to write a reader in another language; its section 9 lists the
requirements for a minimal reader.

## 5. Porting to a new platform

Run `cargo test --release --features test-internals --lib` on the new platform and report the result, including
successful runs.
