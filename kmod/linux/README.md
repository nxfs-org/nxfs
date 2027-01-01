# NXFS Linux kernel module (experimental, for virtual machines only)

This module provides NXFS as an in-kernel Linux filesystem. It consists of a C
layer for the VFS and the block layer, and the same Rust engine that the FUSE
program uses, built for the kernel.

**Status: experimental preview.** The module has not been tested sufficiently
for production data. The supported interface on Linux is the FUSE program
([`docs/MOUNT.md`](../../docs/MOUNT.md)).

**Do not load `nxfs.ko` on a production machine.** Build and test it in a virtual
machine (`test/run-tests.sh`).

`mount -t nxfs <device> <directory>` mounts the volume for reading and writing,
as with other Linux filesystems; `-o ro` mounts it read-only. (Version
1.0.0-alpha mounted it read-only by default. Because `mount` of util-linux may
omit `rw` when it calls the kernel, `-o rw` had no effect there.)

[`WRITE_DESIGN.md`](WRITE_DESIGN.md) describes the design of the write path;
[`TODO.md`](TODO.md) lists the remaining work.

## Layout

- `core/`: the engine with a C interface (`nxfs_kmod.h`), built as a `no_std`
  static library. It is not part of the repository workspace.
- `core/build-kernel-obj.sh`: builds `nxfs_core.o` with the compiler settings
  that the kernel uses for its own Rust code.
- `shim/`: the C layer. `nxfs_shim.c` contains the VFS operations, `nxfs_io.c`
  the device I/O, and `nxfs_space.h` the space accounting for dirty pages.
- `test/`: the test suites.

## Build

Requirements:

- the Rust version specified in `rust-toolchain.toml`, with `rust-src`;
- the headers of the target kernel. Only Linux 7.0 has been built and tested;
- `ld.lld`, `ar`, `nm`, `objcopy`, `objdump` and `readelf`.

```sh
make -C kmod/linux/shim                 # for the running kernel
make -C kmod/linux/shim KDIR=/path/to/headers
```

`NXFS_FAULTS=1` adds module parameters for injecting write failures. The tests
require a module built this way (including one supplied through `NXFS_KO`); it is
not intended for any other use.

The Rust object is built first. The script uses `RUSTC_BOOTSTRAP=1`, because the
flags for return thunks, call padding and `-Zbuild-std` are not stable yet. The
build fails if the object contains a relocation, indirect call, plain return or
SIMD register that the kernel would not accept.

## Tests

The Rust core has unit tests that run without a kernel. They must run one at a
time, because a failed allocation that one test provokes marks the volume check
of another as incomplete:

```sh
cd kmod/linux/core && cargo test --release -- --test-threads=1
```

All other suites run in virtual machines with the same kernel as the module. None of
them loads the module on the host or requires root privileges.

```sh
# Ubuntu: the image of the running kernel, without root
apt download linux-image-unsigned-$(uname -r) && dpkg-deb -x linux-image-unsigned-*.deb k
KERNEL=$PWD/k/boot/vmlinuz-$(uname -r) kmod/linux/test/run-tests.sh [WORKDIR] [SEEDS]
```

The tests also require `qemu-system-x86_64` with KVM, a static busybox, `cpio`
and `fusermount3`. `run-tests.sh` first verifies that

- a volume written through FUSE (all file types, 3,000 entries in one
  directory, compressed, inline and sparse files) is identical when read through
  the module: mode, size, links, owner, times, blocks, the SHA-256 of every file
  and the target of every link;
- `-o ro` refuses changes and leaves the volume unchanged, byte for byte, and a
  mount without options is writable;
- four concurrent readers return the same data as the reference;
- volumes with random corruption (`test/corrupt.py`) never crash the kernel.

It then runs the suites below. Each suite can also be run individually, or be
skipped by setting its variable to 0.

| Suite | Variable | Coverage |
|---|---|---|
| `run-btree-corrupt.sh` | `RUN_BTREE` | A single corruption in a tree node returns a proper error and causes no kernel warnings. |
| `run-unclean.sh` | `RUN_UNCLEAN` | A volume interrupted during a commit is mounted or rejected exactly as through FUSE: same commit, free space and listing. |
| `run-xattr.sh` | `RUN_XATTR` | Extended attributes on a read-only mount are identical to those seen through FUSE. |
| `run-statx.sh` | `RUN_STATX` | ACL enforcement for several users and groups; the fields of `statx`. |
| `run-mem.sh` | `RUN_MEM` | Reading with 160 MiB of memory while other programs exhaust it. Beforehand, on the host: each allocation of a read-only mount and of the read calls fails individually, and then together with all subsequent ones. |
| `run-rw-meta.sh` | `RUN_RW_META` | Creating, renaming, linking and removing files gives the same result as FUSE; attributes and ACLs; freeze and remount; deleted open files; machine resets; failed device writes. |
| `run-rw-data.sh` | `RUN_RW_DATA` | File contents compared with an in-memory copy, on the module and on FUSE; full volumes; dirty pages at freeze, remount and unmount; lost batches; `fsx`. |
| `run-rw-crash.sh` | `RUN_RW_CRASH` | Power loss at random times, including a disk that loses its cache: all data confirmed by `fsync` is present and `nxfs fsck` reports no errors. |
| `run-rw-mem.sh` | `RUN_RW_MEM` | Writing 400 MiB with 160 MiB of memory, up to activation of the OOM killer. |
| `run-rw-mmap.sh` | `RUN_RW_MMAP` | Writable shared mappings: end of file, truncate, freeze, full volumes, pinned pages, `fsx`. |
| `run-rw-panic.sh` | `RUN_RW_PANIC` | A panic of the Rust core at a random allocation, during writing, reading, mounting and unmounting: the call fails, the mount turns read-only, nothing hangs, and a new mount in the same kernel holds all data confirmed by `fsync`. |
| `run-rw-range.sh` | `RUN_RW_RANGE` | `fallocate` (default, `KEEP_SIZE`, `PUNCH_HOLE`, `ZERO_RANGE`), `SEEK_DATA`/`SEEK_HOLE`, and `FICLONE`/`FICLONERANGE`, including dirty pages, shared mappings, `RLIMIT_FSIZE`, privilege stripping, two-inode locking, full volumes, abort/read-only behavior, and FUSE parity. |
| `run-rw-model.sh` | `RUN_RW_MODEL` | Reserved-space writes on full volumes beside concurrent `fsync`, `sync`, and another writer; stale-error isolation (`old-errors`); and randomized file operations against an in-memory model on roomy and nearly full volumes. |
| `run-xfstests.sh` | not part of `run-tests.sh` | The generic group of xfstests, about two hours. Requires a built tree of xfstests (`XFSTESTS`). The known failures are listed in `TODO.md`. |
| `run-nfs.sh` | not part of `run-tests.sh` | The NFS server of the kernel exports a volume to a client in the same VM: files, `fsx`, `fsstress`, locks, a new mount of the volume while the client writes, and the loss of the machine. Requires `XFSTESTS`, and nfs-utils and rpcbind on the host or unpacked in `NFS_ROOT`. |
| `run-rw-soak.sh` | not part of `run-tests.sh` | Mixed load for `HOURS`, with power loss at random times and a check after each. |

`fsx` requires `FSX_SRC=.../xfstests-dev/ltp/fsx.c`. To test with a lockdep
kernel, run the suites individually, with its image as `KERNEL` and a module
built for it as `NXFS_KO` (`run-tests.sh` always builds its own module).
`run-rw-data.sh`, `run-rw-crash.sh`, `run-rw-mem.sh`, `run-rw-mmap.sh`,
`run-rw-panic.sh`, `run-rw-range.sh` and `run-rw-model.sh` then
verify that lockdep is still active at the end. Tests with failing allocations
require a kernel with `failslab`; without it, that part reports `skipped`.

A module built for a kernel with `CONFIG_KASAN_GENERIC` contains a Rust core that is
instrumented as well: each access to memory is checked, except for variables on the
stack and static ones. The build selects this from the configuration of the kernel.
A report of KASAN makes the test fail.

## Supported features

- Single-device volumes. The module mounts the default subvolume, or another subvolume or
  snapshot with `subvol=NAME` or `subvolid=N`. All mounts of a volume show the same
  subvolume: a mount or remount that asks for a different one returns `EBUSY`.
- Reading: files (read-ahead, folios of up to 64 KiB, checksum verification of
  all data read), directories, links, `statfs`, `statx` with the creation time
  and the "compressed" attribute.
- Writing: `write` with `O_APPEND`, `O_SYNC` and `O_DSYNC`,
  `splice`, `sendfile`, `truncate`, `fallocate` (default, `KEEP_SIZE`,
  `PUNCH_HOLE`, `ZERO_RANGE`), `SEEK_DATA`/`SEEK_HOLE`, `FICLONE`/
  `FICLONERANGE`, `copy_file_range` (shares aligned plain blocks), `fsync`,
  `fdatasync`, `mmap` including writable shared mappings, `msync`. Space is
  reserved when a write succeeds: "no space left" is returned by `write`, not
  later by `fsync`. A store into a mapping for which no space is available
  receives `SIGBUS`.
- `chattr +c`, `chattr -c` and `lsattr` for regular files: whether the data written to
  the device from then on is compressed. This includes data that is still in memory.
- `chattr +i` and `chattr +a` (and `-i`, `-a`) for regular files and directories: the
  file cannot be changed, or data and names can only be added. Changing them requires
  `CAP_LINUX_IMMUTABLE`. As with ext4, a descriptor that was opened for writing before
  `chattr +a` can still overwrite data.
- Snapshots of the mounted subvolume, and the list and the deletion of subvolumes, with
  `nxfs snapshot`, `subvols` and `delete-subvol --mount DIR` as root. A snapshot contains
  every write that had completed before, including those through a mapping. Writers wait
  while it is created.
- `nxfs send --mount DIR` as root: a full or incremental backup of a read-only snapshot
  while the volume is in use. The volume stays mounted, and the snapshot cannot be
  deleted, until the command ends. The calls (`ioctl`) are described in
  [`shim/nxfs_ioctl.h`](shim/nxfs_ioctl.h) and require `CAP_SYS_ADMIN`.
- `nxfs fsck --online DIR` as root: a check of the metadata of the last commit while the
  volume is in use. Names and the contents of files are not checked. Nothing is written.
- `FIEMAP` (`filefrag`): the place of a file on the device, with the marks for
  compressed, shared, preallocated and inline data. "Shared" includes data that a
  snapshot could still refer to.
- `O_DIRECT`, without any rule for the alignment: the data passes through the page
  cache, because copy-on-write and checksums require stable pages. A write returns
  when the data is on the device, and removes it from the cache. The data of a small
  file is stored with the metadata and reaches the device with the next commit.
- `create`, `mkdir`, `mknod`, `symlink`, `link`, `unlink`, `rmdir`, `rename`
  with `RENAME_NOREPLACE`, `RENAME_EXCHANGE` and `RENAME_WHITEOUT`, `chmod`, `chown`,
  `utimensat`.
- `O_TMPFILE`: a file without a name, to which `linkat` can give one. After a
  crash, a file that has no name is removed.
- File handles (`name_to_handle_at`, `open_by_handle_at`), which stay valid after a new
  mount and belong to one subvolume. The NFS server of the kernel uses them to export the
  volume. This has been tested with NFS 3 and 4.2 and one client on the same machine
  (`run-nfs.sh`), not over a network.
- overlayfs, with its upper and work directories on NXFS.
- Extended attributes `user.*`, `trusted.*` and `security.*`, and POSIX ACLs,
  readable and writable. New files inherit the default ACL of their directory,
  and new files, directories, symlinks and special files receive initial
  `security.*` labels (SELinux, Smack) via `security_inode_init_security()` in
  the same transaction as creation.
- Mount options: `ro`, `rw`, `sync`, `dirsync`, `commit=SECONDS`, `discard`,
  `nodiscard`, `compress` and `nocompress` (new data with LZ4, on a volume made with
  `--lz4`), `noatime`, `relatime`, `strictatime`, `nodiratime`, and with `ro`
  also `norecovery`: a read-only mount never writes to the device; `subvol=NAME`,
  `subvolid=N`. Remount in both directions, `fsfreeze`.
- Replacing a file by renaming a new one over it: the data of the new file is
  written before the rename, so that programs that do not call `fsync` do not
  leave an empty file after a crash.
- `fstrim` (`FITRIM`), which reports all free blocks to the device. Blocks that one of
  the last commits still needs are left out.
- The shutdown call of Linux (`EXT4_IOC_SHUTDOWN`, `XFS_IOC_GOINGDOWN`), for the
  administrator: with everything written, with the open transaction committed, or
  immediately. The mount then behaves as after a failed commit.
- After a failed commit, which is normally the result of a failed device write,
  the mount becomes read-only and every `fsync` returns `EIO` until the volume
  is mounted again. Reads continue to work.

## Unsupported features

| Feature | Behaviour |
|---|---|
| Pools (several devices) | mount: `EOPNOTSUPP` |
| Encrypted subvolumes | mount: `ENOKEY` |
| `rw` for a read-only snapshot | mount: `EROFS` (`mount` then mounts it read-only) |
| `receive` on a mounted volume | `nxfs` reports an error; it works on the unmounted volume |
| `rw` on a volume whose newest commit is unusable, or that is read-only | mount: `EROFS` |
| `fallocate` (`COLLAPSE_RANGE`, `INSERT_RANGE`, `UNSHARE_RANGE`, `NO_HIDE_STALE`, `PUNCH_HOLE` without `KEEP_SIZE`, `PUNCH_HOLE` with `ZERO_RANGE`) | `EOPNOTSUPP` |
| `nex.*` attributes | readable; writing returns `EPERM` |
| `chattr`, except `c`, `i` and `a` | `EOPNOTSUPP` |
| Swap files, ID-mapped mounts | rejected by the kernel |

`TODO.md` lists these and all other open items, including further kernel versions,
packages, signed modules, and extended runs with the kernel debugging tools.
