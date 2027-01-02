# NXFS

NXFS is a copy-on-write filesystem written in Rust. It provides checksums for all data
and metadata, snapshots, mirroring and RAID-Z. The core is a library with no operating
system dependency: the same code runs on Linux, on bare metal and under UEFI. On Linux,
NXFS is used through the `nxfs` command and a FUSE mount.

> **This is an alpha release. Keep a second copy of all data stored on it.**
> The on-disk format is version 1 and is designed to be extended: volumes created with
> `v1.0.0-alpha` remain usable with every later version
> ([`docs/v1/COMPATIBILITY.md`](docs/v1/COMPATIBILITY.md)).

- **Toolchain:** Rust 1.100.0, pinned in `rust-toolchain.toml`.
- **Licence:** `GPL-2.0-only`; commercial licences are available ([`LICENSING.md`](LICENSING.md)).

## Features

- **Data integrity.** Every data and metadata block has a CRC32C checksum. Metadata nodes
  also record their own address, generation and tree, so stale or misplaced blocks are
  detected even when their checksum is valid. Reads return verified data only.
- **Crash consistency without a journal.** Each commit, regardless of size, moves the
  volume to its new state atomically. No replay is required after a crash.
- **Snapshots and clones.** Read-only or writable, created instantly. `nxfs send`
  replicates a snapshot to another volume, in full or incrementally.
- **Pools.** Two-way and three-way mirrors, RAID-Z1 and RAID-Z2, with scrub and rebuild.
  Members can be added, replaced and removed. RAID-Z always writes full stripes and
  therefore has no write hole.
- **Reliable behaviour on full volumes.** Without snapshots, files can always be deleted.
  With snapshots, a deletion can fail with "no space"; deleting a snapshot always succeeds
  ([`docs/v1/SPACE.md`](docs/v1/SPACE.md)).
- **POSIX file support.** Hard links, symbolic links, device nodes, extended attributes,
  POSIX ACLs, preallocation, sparse files, block-sharing copies, inline storage of small
  files, and optional LZ4 compression (`mount -o compress` on volumes formatted with
  `--lz4`, or `chattr +c` for a single file).
- **Check and repair.** `nxfs fsck` performs a complete read-only check. Repair runs only
  on explicit request ([`docs/v1/REPAIR.md`](docs/v1/REPAIR.md)).
- **Encrypted subvolumes** (experimental, see below).

## Current limitations

- NXFS has not yet been in long-term daily use.
- ARM support has been tested under emulation; testing on physical hardware is pending.
- Physical power-loss testing covers a USB flash drive and an NVMe drive in a USB enclosure.
  Each was disconnected twelve times during writes without losing any confirmed data
  ([`docs/TESTING.md`](docs/TESTING.md) 7). For drives connected directly by PCIe or SATA,
  power loss has only been simulated, at every individual write.
- The encryption has not been reviewed by an independent party.
- Encrypted subvolumes do not support snapshots, clones or send.
- A volume must be unmounted for full checking (including namespace and data) and repair; `fsck --online` checks
  metadata of a mounted volume.
- Reads run in parallel; modifications are serialised.
- The Linux kernel module in `kmod/linux` is an experimental preview, intended for virtual
  machines only.
  **Warning:** In 1.0.0-alpha, the kernel module can crash the system under heavy load. This is
  corrected in 1.0.1-alpha; do not use the module of 1.0.0-alpha.

## Getting started

NXFS requires Linux, `fusermount3` and Rust. A volume can be stored in a regular file, so
no spare drive is needed.

```bash
cargo install nxfs --version 1.0.1-alpha --locked --features fuse
# or, in the source directory: cargo install --locked --path . --features fuse

nxfs mkfs disk.img 262144                    # 1 GiB, in blocks of 4 KiB
mkdir -p ~/nxfs
nxfs mount disk.img ~/nxfs                   # runs until unmounted

# in a second terminal
cp -r ~/Documents ~/nxfs/
nxfs snapshot --mount ~/nxfs first --read-only
fusermount3 -u ~/nxfs
```

Wait for the `nxfs mount` process to exit before disconnecting a drive: `umount` can return
before all data has been written.

A two-way mirror, and a backup with `send`:

```bash
nxfs mkfs a.img,b.img 262144 --profile mirror2
nxfs scrub a.img,b.img

nxfs snapshot disk.img day1 --read-only
nxfs send disk.img day1 -o day1.nxfs
nxfs mkfs backup.img 262144
nxfs receive backup.img -i day1.nxfs

# later: only the changes since day1
nxfs snapshot disk.img day2 --read-only
nxfs send disk.img day2 --parent day1 | nxfs receive backup.img
```

## Commands

`IMG` is a single image or device, or a comma-separated list of pool members
(`a.img,b.img`).

```text
  nxfs mkfs <IMG> <blocks> [--lz4] [--profile mirror2|mirror3|raidz1|raidz2|single] [--group <blocks>] [--name <name>] [--basic] [--force]
                                        --basic: keep the first subvolume readable by boot
                                        loaders (no compression, no pool)
                                        --force: overwrite existing content
  nxfs fsck <IMG> [--unlock ...]        read-only check
  nxfs fsck --online <MOUNT>            read-only metadata check of a mounted volume
  nxfs repair <IMG> [--raise-refcounts] [--trust-data] [--salvage] [--drop-tree=<number>] [--unlock ...]
  nxfs statfs <IMG>
  nxfs features <IMG>                   list the features required to open the volume
  nxfs upgrade <IMG> --drop-unused      remove features that are no longer in use
  nxfs name <IMG> [new-name]            show or change the name of the volume ('' for none)
  nxfs new-id <IMG>                     assign a new UUID to a copy of a volume
  nxfs grow <IMG> [blocks]              enlarge the volume to the size of its device, or to the
                                        given number of blocks (extends an image file)
  nxfs ls <IMG> [path]
  nxfs cat <IMG> <path>
  nxfs write <IMG> <path> <content>
  nxfs mkdir <IMG> <path>
  nxfs rm <IMG> <path>
  nxfs snapshot <IMG|--mount DIR> <name> [--read-only]
  nxfs subvols <IMG|--mount DIR>
  nxfs set-default <IMG> <subvol-id>
  nxfs delete-subvol <IMG|--mount DIR> <name|id>
  nxfs send <IMG|--mount DIR> <snapshot> [--parent <snapshot>] [--lz4] [-o FILE|-]
  nxfs receive <IMG> [-i FILE|-] [--name <new-name>] [--basic]
  nxfs send-info [-i FILE|-]
  nxfs crypt create <IMG> <name> [--passphrase | --passphrase-fd N] [--key-file F] [--argon2-mem-mib M] [--recovery-key-out FILE] [--lz4]
  nxfs crypt add-slot <IMG> <name|id> (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N) (--new-key-file F | --new-passphrase | --new-passphrase-fd N) [--argon2-mem-mib M]
  nxfs crypt remove-slot <IMG> <name|id> <index> (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N)
  nxfs crypt list-slots <IMG> <name|id>
  nxfs scrub <IMG>                      pools: verify every copy and repair damaged ones
  nxfs members <IMG>                    pools: list the members with their numbers and states
  nxfs rebuild <IMG>                    pools: resynchronise members that missed changes
  nxfs replace <IMG> <number> <NEW> [blocks] [--force]  pools: replace a member with a new device and rebuild it
  nxfs add <IMG> <NEW> [blocks] [--force]  pools: add a member
  nxfs remove <IMG> <number>            pools: move the data off a member and remove it
  nxfs keep <IMG> <number>              pools: cancel an unfinished removal
  nxfs mount <IMG> <mountpoint> [--read-only] [--allow-other|--no-allow-other] [-o <opts>] [--unlock ...]
    --unlock <name|id> (--key-file F | --passphrase | --passphrase-fd N | --recovery-key | --recovery-key-fd N)
              mount: mount this encrypted subvolume; unmounting locks it
              fsck, repair: include its contents (can be repeated)
    mount -o: commit=N  seconds between automatic commits (1-300, default 5)
              degraded  pools: permit writes while members are missing, with reduced redundancy
              part=DEV  pools with diverged members: continue with the part that contains this
                        device (path or uuid) and discard changes that exist only on the others
              ro, dirsync, noatime, strictatime, nodiratime, suid, dev, noexec  as for other
                    file systems (default: relatime, nosuid, nodev)
              sync  commit every call (no batching)
              threads=N  frontend workers for file reads (1-16, default min(4, cores))
              negative_ttl=N  negative dentry cache seconds (0-300, default 1)
              attr_ttl=N  name/attribute cache seconds (0-300, default 30)
              noinline  store the data of small files in separate blocks, not in the tree
              compress  compress new file writes with LZ4 (requires a volume formatted with --lz4)
              nodiscard  do not report freed blocks to the device
              writeback  enable kernel writeback caching (default off)
              control=PATH  override control socket path
              nocontrol  disable the control socket
              subvol=NAME  mount this subvolume or snapshot instead of the default
              subvolid=N  mount subvolume number N instead of the default
  --degraded, --part DEV  before any other command: same as the mount options
```

- **`mkfs`** refuses to overwrite existing content and reports what it found. `--force`
  overrides this check and destroys the existing content. `add` and `replace` apply the
  same check to a new device. If several images are given without `--profile`, the pool is
  created as `mirror2`.
- **Small files** of up to 1,919 bytes are stored inline in the metadata, by every mount and
  every command. `mount -o noinline` disables this for new data.
- **`--group`** sets the block group size: a power of two from 32768 blocks (128 MiB) to
  262144 blocks (1 GiB, the default). Pools with small members select smaller groups
  automatically.
- **`fsck`** never modifies the volume. **`repair --salvage`** rebuilds damaged subvolume
  trees from the remaining data and reports everything it could not recover as `LOST:` lines
  with file names. Reading a lost part of a file returns an error; restore or delete the
  file. Salvage is limited to what the device can read. If the drive is failing, copy it to a
  healthy drive first (for example with `ddrescue`) and salvage the copy.
- **`send`** requires a read-only snapshot. `receive` creates a new read-only subvolume; an
  interrupted `receive` is cleaned up by the next mount.
- **`new-id`** assigns a new identity to a copy of a volume, for example when one image is
  written to several drives.
- **`grow`** extends a single-device volume after its partition has been enlarged or the
  volume has been copied to a larger drive. Existing files are preserved. The volume must be
  unmounted. A volume cannot be shrunk, and can be grown up to 32 times. Pools are extended
  with `nxfs add`; a single additional drive is not always sufficient
  ([`docs/GUIDE.md`](docs/GUIDE.md) 6).

### Pools

- **Member failure while mounted:** the pool continues to operate as long as all data
  remains readable, and `mount` reports the failed member. Replace it with `nxfs replace`.
- **Member missing at mount time:** new data is only written where full redundancy is
  available. If that is not possible, as in a two-way mirror with one drive, the pool is
  read-only. `-o degraded` permits writes with reduced redundancy.
- **Returning member:** a read-write mount resynchronises it in the background;
  `nxfs rebuild` does the same without a mount.
- **Diverged members** (for example, both halves of a mirror were written separately with
  `-o degraded`): NXFS never merges them. The mount requires an explicit choice
  (`-o part=DEV`). To keep data that exists only on the other part, mount that part alone and
  copy the data first.
- **"a commit that ... does not know is on ..."**: a returning member holds a final commit of
  its own, for example one interrupted by a power failure, and the member that could confirm
  whether it was completed is missing. NXFS does not decide automatically. Connect the missing
  member. If it has failed permanently, continue with `-o part=DEV`, using a device that the
  message suggests for `part`; the returning member is then resynchronised.
- **`replace`** opens the pool from the remaining members: `nxfs replace a.img 1
  new.img 262144`. Several members can be replaced in one command: `nxfs replace a.img 1,2
  new1.img,new2.img 262144`. `nxfs members` lists the member numbers. If the old drive is
  still partly readable, include it (`nxfs replace a.img,b.img 1 new.img`) so that it can
  supply blocks that are damaged on the other members.
- **`rebuild`, `replace` and `remove`** continue past blocks without a valid copy so that
  redundancy is restored for all other data. These blocks are listed and the command returns
  an error; `nxfs fsck` identifies the affected files.

## Mounting

- Linux 5.10 or newer is required. Older kernels have known FUSE defects: versions 5.4 to 5.7, for
  example, can return stale cached data after `copy_file_range` has written to a file.
- The mount runs in the foreground until it is unmounted. Ctrl-C, `SIGTERM` and closing the
  terminal (`SIGHUP`) also save all changes and unmount. If programs are still using the
  mount, it is closed after 5 to 25 seconds, or sooner on a second Ctrl-C. The exit status is
  non-zero if changes could not be saved, including changes still held by the kernel. After a
  plain `umount`, failures that `fsync`, `msync` or `close` has already reported to the
  application are not reflected in the exit status; failures after the last `close`, for example
  of a memory map, are.
- After an I/O error, or if the underlying disk is full, unsaved changes are lost. All
  further modifications, `fsync` calls and `close` calls on files open for writing then fail
  with an I/O error, while reads continue from the last committed state. Unmount, resolve the
  cause and mount again.
- If the daemon is killed (`kill -9`, out of memory), programs using the mount receive
  errors. Unmount with `fusermount3 -uz <dir>` and mount again. If a program remains blocked,
  abort the connection with `echo 1 > /sys/fs/fuse/connections/<N>/abort`, where `<N>` is the
  number after `0:` in the mount's line in `/proc/self/mountinfo`. In a container without
  fusectl (`mount -t fusectl none /sys/fs/fuse/connections`), the mount prints a warning that
  programs can block.
- `umount` can return before all data has been written. The `nxfs mount` process exits once
  the volume is closed; wait for it before disconnecting a device.
- A volume in use is locked. A second `mount` waits up to two minutes for the first to
  finish; other commands report that the volume is in use.
- `--read-only` requests a read-only mount. Volumes that the engine can only open read-only
  (unknown `ro_compat` feature, damaged newest commit slot, read-only subvolume or snapshot, some
  degraded pools) are also mounted read-only by the kernel.
- Permissions are enforced by the kernel (`default_permissions`).
- File reads are served by several threads (`-o threads=N`); modifications are serialised.
- `cp` can share blocks through `copy_file_range`. `cp --reflink=always` is not supported,
  because FUSE does not forward that request.
- Each mount provides a control socket, accessible only to its owner and root, for
  `nxfs snapshot`, `subvols`, `delete-subvol` and `send` with `--mount DIR`. `-o nocontrol`
  disables it. A snapshot includes every write that completed before it was requested.

## Encrypted subvolumes (experimental)

The encryption has not been reviewed by an independent party. **Use it for test data only**,
and store the recovery key in a separate location.

```bash
nxfs crypt create disk.img vault --passphrase   # also prints a recovery key
mkdir -p /tmp/vault
nxfs mount disk.img /tmp/vault --unlock vault --passphrase
fusermount3 -u /tmp/vault                       # unmounting locks it
nxfs fsck disk.img --unlock vault --passphrase  # includes the encrypted contents
```

- A mount exposes one subvolume: the default one, the one selected with `-o subvol=` or
  `-o subvolid=`, or the one selected with `--unlock`.
- File contents, names, sizes, timestamps and attributes are encrypted and authenticated.
  The name of the subvolume, the space it uses and the time at which that space was written
  remain visible ([`docs/v1/ENCRYPTION.md`](docs/v1/ENCRYPTION.md)).
- Decrypted data and keys can be written to swap while the volume is mounted; use encrypted
  swap.

## Library

The engine works with any implementation of the `BlockDevice` trait.

```rust
use nxfs::{MemoryDisk, Volume};

fn main() -> nxfs::Result<()> {
    let now = (1_767_225_600, 0); // seconds, nanoseconds
    let disk = MemoryDisk::new(16_384); // 64 MiB in blocks of 4 KiB
    let mut vol = Volume::format(disk, [1; 16], [2; 16], now)?; // use random ids

    let root = vol.root()?;
    let file = vol.create(root, b"hello.txt", 0o644)?;
    vol.write_at(file, 0, b"hello")?;
    vol.snapshot(b"first", true)?;

    let mut buf = [0u8; 5];
    vol.read_at(file, 0, &mut buf)?;
    assert_eq!(&buf, b"hello");
    vol.unmount()?;
    Ok(())
}
```

For bare metal and UEFI, disable the default features:

```bash
cargo build --lib --no-default-features --target x86_64-unknown-none
cargo build --lib --no-default-features --target x86_64-unknown-uefi
```

A project that uses the crate on these two targets has to set two compiler flags in its own
`.cargo/config.toml`. Cargo does not take them from a dependency, and without them the
encryption crates `aes` and `polyval` do not compile:

```toml
[target.x86_64-unknown-none]
rustflags = ["--cfg", "aes_force_soft", "--cfg", "polyval_force_soft"]

[target.x86_64-unknown-uefi]
rustflags = ["--cfg", "aes_force_soft", "--cfg", "polyval_force_soft"]
```

`nxfs::engine::boot` is a compact, allocation-free, read-only reader for boot loaders
(single-device volumes). Run `cargo doc --open` for the API reference.

Cargo features: `cli` (default: the `nxfs` command), `fuse` (adds `mount`),
`test-internals` (testing only; never enable it for production volumes).

## Performance

Median of five rounds on an older laptop with an NVMe drive. The FUSE mount is the supported
interface; the kernel module is a preview. Measured with 1.0.0-alpha: in 1.0.1-alpha, the kernel
module creates files about a third more slowly, and overwrites and SQLite updates are about twice as
fast ([`docs/SPEED.md`](docs/SPEED.md) 2).

| | NXFS, FUSE | NTFS, FUSE (`ntfs-3g`) | NXFS, kernel | ext4 | Btrfs | ZFS |
|---|---:|---:|---:|---:|---:|---:|
| Write a large file, MiB/s | 1,008 | 639 | 1,060 | 1,012 | 655 | 1,054 |
| Read a large file, MiB/s | 985 | 479 | 1,264 | 1,293 | 1,249 | 1,230 |
| Create files, per second | 13,886 | 12,956 | 53,961 | 42,275 | 64,530 | 42,386 |
| Write 4 KiB and `fsync`, per second | 266 | 548 | 254 | 175 | 231 | 404 |
| SQLite, updates per second | 4,370 | 8,034 | 15,825 | 37,203 | 20,302 | 23,166 |

Sequential throughput is high. Database workloads and the first listing of a large directory
are comparatively slow. Complete results, including XFS, bcachefs and F2FS, a second computer
with a SATA SSD, and the methodology: [`docs/SPEED.md`](docs/SPEED.md).

## Testing

```bash
cargo test --features test-internals     # the engine and the command line
scripts/gates.sh quick                   # required for every change
```

`scripts/gates.sh` runs the complete verification with memory and time limits: simulated
power loss at every write, damaged images, randomised pool histories with failing members,
randomised file operations compared against a regular directory, and pjdfstest. Results for
`v1.0.1-alpha`: [`docs/TESTING.md`](docs/TESTING.md) 6.

## Documentation

| Document | Contents |
|---|---|
| [`docs/GUIDE.md`](docs/GUIDE.md) | User guide |
| [`docs/FEATURES.md`](docs/FEATURES.md) | Features, limitations and roadmap |
| [`docs/CHANGES.md`](docs/CHANGES.md) | Changes in each version, known faults |
| [`docs/UPGRADES.md`](docs/UPGRADES.md) | Upgrades and volume compatibility |
| [`docs/SPEED.md`](docs/SPEED.md) | Benchmarks against seven other filesystems |
| [`docs/PLATFORMS.md`](docs/PLATFORMS.md) | x86, ARM, bare metal and UEFI |
| [`docs/MOUNT.md`](docs/MOUNT.md) | Command line and mount reference: durability, options, limitations |
| [`docs/API.md`](docs/API.md) | Library reference |
| [`docs/TESTING.md`](docs/TESTING.md) | Test methodology and results |
| [`docs/v1/FORMAT.md`](docs/v1/FORMAT.md) | On-disk format specification |
| [`docs/v1/COMPATIBILITY.md`](docs/v1/COMPATIBILITY.md) | Format evolution and compatibility rules |
| [`docs/v1/SPACE.md`](docs/v1/SPACE.md) | Space accounting and full-volume guarantees |
| [`docs/v1/NAMESPACE.md`](docs/v1/NAMESPACE.md) | Files, directories and attributes |
| [`docs/v1/POOLS.md`](docs/v1/POOLS.md) | Multi-device pools |
| [`docs/v1/REPAIR.md`](docs/v1/REPAIR.md) | Check, repair and salvage |
| [`docs/v1/ENCRYPTION.md`](docs/v1/ENCRYPTION.md) | Encrypted subvolumes |
| [`docs/v1/STREAM.md`](docs/v1/STREAM.md) | Send and receive |

## Support

Report bugs and suggestions in the [issue tracker](https://github.com/nxfs-org/nxfs/issues).
For other enquiries, write to <hello@nxfs.org>. To report a security vulnerability, see
[`SECURITY.md`](SECURITY.md).

## Licence

NXFS is free software, licensed under the GNU General Public License, version 2 only
([`LICENSE`](LICENSE)). Commercial licences are available for uses that the GPL does not
permit; see [`LICENSING.md`](LICENSING.md). Contributions are accepted under the
[Contributor Licence Agreement](CLA.md).

Copyright © 2026 Vishal Bagade.
