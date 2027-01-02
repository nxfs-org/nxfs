# Features and roadmap

Status of `v1.0.1-alpha`. **Available** means implemented, tested, and usable through the `nxfs` command and
the FUSE mount on Linux. Section 5 describes the maturity of the release.

## 1. Available

| | |
|---|---|
| **Data integrity** | |
| Checksums | CRC32C on every data and metadata block, verified on every read. Metadata nodes also verify their location, generation and tree |
| Crash consistency | each commit moves the whole volume to its new state atomically. No journal, no replay, and no check required after a crash |
| Full volumes | files can always be deleted, and commits never fail for lack of space (with snapshots: see section 3) |
| Error handling | a damaged block returns an error, never incorrect data. The log identifies the block, `fsck` the affected files |
| **Snapshots and replication** | |
| Snapshots | created instantly, read-only or writable. Any subvolume or snapshot can be mounted via `-o subvol=NAME` or `-o subvolid=N`. On a mounted volume the command can wait after a large deletion; other programs are not blocked |
| Rollback | any snapshot can become the default subvolume (`set-default`) |
| Clones | `cp` shares the blocks of a file instead of copying them (coreutils 9.0 or newer) |
| Replication | `send` and `receive`, full or incremental, to another volume or to a file; also from a mounted volume |
| **Pools** | |
| Profiles | two-way and three-way mirrors, RAID-Z1, RAID-Z2; up to 16 members. A new pool requires members of equal size; members added later can be larger |
| Fault tolerance | continues without a failed member, repairs damaged copies from valid ones, verifies all copies with `scrub` |
| Member management | `replace`, `add`, `remove`, `rebuild` |
| **Files** | |
| Types | files, directories, hard links, symbolic links, device nodes, pipes, sockets |
| Attributes | owner, mode, POSIX ACLs, extended attributes up to 64 KiB (the Linux limit; 1 MiB through the library), 64-bit timestamps with nanosecond resolution |
| Space efficiency | sparse files, `fallocate`, inline storage of small files (up to 1,919 bytes) in the metadata |
| Discard | freed blocks are reported to the device (TRIM) |
| Limits | volumes up to 1 EiB, files up to 8 EiB. Single-device volumes can be grown, pools can be extended with members |
| **Maintenance** | |
| `fsck` | complete read-only check; `fsck --online` runs a read-only metadata check on a mounted volume |
| `repair` | corrects what can be determined with certainty; `--salvage` recovers all readable data and reports what was lost |
| **On-disk format** | |
| Specification | every byte is documented in [`v1/`](v1/), and an independent reader was written from the specification alone |
| Extensibility | volumes remain usable with every later version: [`UPGRADES.md`](UPGRADES.md) |
| **Library** | the same engine without an operating system: [`PLATFORMS.md`](PLATFORMS.md) |

## 2. Partially available

| | Available | Missing |
|---|---|---|
| **Encrypted subvolumes** | AES-256-GCM-SIV for contents, names and attributes; passphrases, key files, recovery key | independent review; snapshots, clones and `send`; access to more than one subvolume at a time. For test data only |
| **Protected files** | `chattr +i` (immutable) and `chattr +a` (append only) for regular files and directories | Other tools and versions before this one keep the attributes and do not enforce them |
| **LZ4 compression** | reading and writing in the engine; compressed backups with `send --lz4`; mount option `-o compress` for new writes on volumes formatted with `mkfs --lz4` (and `crypt create --lz4` for encrypted subvolumes); per file with `chattr +c` | a directory does not pass the attribute on to new files |
| **Linux kernel module** | reading and writing single-device volumes | see [`../kmod/linux/TODO.md`](../kmod/linux/TODO.md). For virtual machines only |

## 3. Limitations

- **A mount exposes one subvolume.** Any subvolume or snapshot can be mounted with `-o subvol=NAME` or
  `-o subvolid=N`, but two subvolumes of the same volume cannot be mounted at the same time.
- **Full check, repair and scrub require an unmounted volume.** `fsck --online` checks the metadata of a mounted volume,
  but not names, directories and file data.
- **Single-device volumes cannot be shrunk.** Members can be removed from a pool.
- **Existing data is not rebalanced across new members.** As a result, adding one drive to a full mirror provides
  no additional space ([`GUIDE.md`](GUIDE.md) 6).
- **Modifications are serialised.** Reads run in parallel.
- **Quotas and case-insensitive directories** are not supported.
- **Deduplication** is available to programs such as `duperemove` through the kernel module only (`FIDEDUPERANGE`).
  NXFS does not search for equal data itself, and compressed data cannot be shared in this way.
- **Deleting files on a full volume with snapshots** can fail, because the snapshots still reference the data.
  Deleting a snapshot always succeeds.
- **Truncating a file to an arbitrary size on a full volume** can fail with "no space", because a size that is not a
  multiple of 4096 bytes requires the last block to be rewritten. Deleting the file, or truncating it to a
  multiple of 4096 bytes, succeeds.
- **`sync` has no effect.** Use `fsync` ([`MOUNT.md`](MOUNT.md) 1).

## 4. Roadmap

No release dates are given. "Existing volumes" states whether a volume created today can use the feature.

| Next | Existing volumes |
|---|---|
| Online `fsck` of names and file data, followed by online `scrub` | yes |
| Rebalancing pool data across added members | yes |
| Snapshots and `send` for encrypted subvolumes, after an independent review | yes |
| Kernel module: pools, long-term tests, packages | yes |

| Later | Existing volumes |
|---|---|
| An intent log for faster `fsync` | yes, when enabled |
| Parallel modifications | yes |
| Zstandard compression | yes, for new data |
| Quotas | yes, when enabled |
| Shrinking volumes | yes |
| Larger tree nodes (16 KiB) | new volumes only |
| Stronger data checksums | undecided |

[`v1/COMPATIBILITY.md`](v1/COMPATIBILITY.md) 8 describes the effect of each feature on older versions.

### Performance outlook

Through FUSE, workloads that consist of many small operations are slower than in an in-kernel filesystem. The
following costs are known (measurements in [`SPEED.md`](SPEED.md)):

| Workload | Cause | Planned improvement | Format change |
|---|---|---|---|
| Creating many files, and databases, through FUSE | each operation passes from the kernel to the `nxfs` process and back | the kernel module; fewer tree searches per operation | no |
| First listing of a large directory | 4 KiB nodes are read individually, and each name requires a separate inode lookup | tree read-ahead; batched inode lookups per directory | no |
| Many small files | writing a file of 5,000 bytes requires 16 tree searches | a single position lookup | no |
| `fsync` after a small change | 19 blocks and two flushes for one modified block | an intent log for `fsync` | optional feature |
| Files that grow in small steps | each step creates its own extent | merging adjacent extents | no |
| Concurrent writers | modifications are serialised | finer-grained locking; the most extensive change on this list | no |
| Commits on pools | members are flushed sequentially | parallel flushes | no |

`-o writeback` already makes small writes several times faster; [`MOUNT.md`](MOUNT.md) 1 describes the trade-off.

## 5. Maturity

NXFS is alpha software. It has been tested extensively ([`TESTING.md`](TESTING.md)) but has not yet been in long-term
production use. **Keep a second copy of all data.**

Not yet tested: physical power loss of drives connected directly by PCIe or SATA (a USB flash drive and an NVMe drive
in a USB enclosure have been tested: [`TESTING.md`](TESTING.md) 7), NFS export over a network, long-term use, and the
items listed in [`PLATFORMS.md`](PLATFORMS.md).
