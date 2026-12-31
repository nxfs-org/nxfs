# Library reference

This document describes the programming interface of the engine: how the calls relate to each other, what the
caller must provide, and which guarantees apply. Exact types are in the code documentation
(`cargo doc --open`). The on-disk format is specified in [`v1/`](v1/), the command line and the
mount in [`MOUNT.md`](MOUNT.md).

The interface can change until version 1.0.0. The format is stable: volumes created with
`v1.0.0-alpha` or later remain usable with every later version.

## 1. Getting started

```rust
use nxfs::{MemoryDisk, Volume};

fn main() -> nxfs::Result<()> {
    let now = (1_798_761_600, 0); // seconds, nanoseconds
    let disk = MemoryDisk::new(16_384); // 64 MiB, in blocks of 4 KiB
    let mut vol = Volume::format(disk, [1; 16], [2; 16], now)?; // use random numbers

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

The library requires only an allocator. Without its default features it is `no_std`.

```bash
cargo build --lib --no-default-features --target x86_64-unknown-none
```

## 2. Caller responsibilities

- **Device.** Any type that implements `BlockDevice`: `read_block`, `write_block`, `total_blocks` and `flush`.
  The default implementation of `flush` does nothing. This is only correct for devices without a write cache; on all
  other devices, commits are not durable without a proper implementation.
  `write_block` may return `Ok` before the block is on stable storage. An error detected later must be
  returned by the next `flush`.
  Implementing `read_blocks` and `write_blocks` for multi-block transfers improves performance. `MemoryDisk` is intended
  for tests; `FileDisk` (Unix) supports files and drives.
- **Exclusive write access.** A device must be open for writing only once. `FileDisk` enforces this with
  a lock. For custom devices this is the caller's responsibility.
- **Time.** The engine has no clock. `mount` and `format` receive the current time, and `set_now` updates it. Times
  are seconds and nanoseconds since 1970. Earlier times are supported: the seconds are an `i64` stored in a `u64`.
- **Random numbers.** `format` requires a random `uuid` and `hash_key`. Creating subvolumes and keys requires
  further random numbers. On supported operating systems the engine obtains them from the system. Elsewhere, set
  `MountOptions::random` or call `set_random_source`; otherwise these calls return `NoRandom`.
- **Checksum acceleration** without an operating system. Every node and data block has a CRC32C checksum.
  On Linux and similar systems the engine detects the CPU instruction at run time. Bare-metal builds
  use slower lookup tables unless they target a CPU with the instruction
  (`-C target-feature=+sse4.2` on x86-64, `+crc` on AArch64) or enable the feature `extern-crc32c`,
  in which case the caller provides the function `nxfs_c_crc32c`.
- **Access control.** The engine stores mode, owner, access control lists and attributes but does not enforce them.
  Enforcement is the caller's responsibility, as is the owner of new files: `set_creator`.
- **Synchronisation.** Modifying calls take `&mut self`. Read calls with the suffix `_shared`
  take `&self`, so that several readers can run in parallel behind a reader-writer lock. This requires the feature
  `shared-reads` and the standard library.

## 3. Opening and closing a volume

| Call | Description |
|---|---|
| `Volume::format`, `format_with` | create a volume; `format_with` also takes the block group size |
| `format_features` | the same, with `WITH_LZ4`, `WITH_INLINE`, `WITH_BASIC` |
| `mount`, `mount_with(…, &MountOptions)` | open a volume and complete any work interrupted by a crash |
| `unmount` | commit, mark the volume as cleanly closed, and return the device |
| `remount` | switch between read-only and writable |
| `into_dev` | return the device without writing |
| `grow` | enlarge a single-device volume, also while files are open; `total_blocks` returns its size |
| `required_features(&dev)` | features required to open a volume; also works for later format versions |

A mount can be **read-only even if this was not requested**: when the newest commit is damaged and an older
one is used, when the volume uses a feature of a later version that prohibits modification, or when a pool lacks
members. `is_read_only` returns this state, `why_read_only` the reason, and `mounted_fallback` the commit
in use. Callers should inform the user.

If the default subvolume cannot be opened, for example because it is damaged, the mount succeeds and
`root` returns `NoDefaultSubvolume` until another subvolume is selected (`is_any_selected`, `select_subvol`). The volume
can therefore still be inspected and repaired.

All options, including the cache size, are documented at `MountOptions`.

## 4. Durability

`set_durability` selects one of two modes:

- **`PerCall`** (the default): every call has been committed when it returns.
- **`Batched { max_dirty_nodes }`**: calls join a running transaction, which is committed by `sync`,
  `fsync`, `commit_batch` or `unmount`, when it reaches its size limit, or when space is short. A crash
  discards an open batch completely, never partially. A later call is never durable without all earlier ones.

A call that consists of a single transaction leaves the volume unchanged if it fails. Calls that work in steps may have
completed some of them: long writes (section 6), a truncate that must first complete an earlier one, `receive`,
`repair`, `scrub`, `rebuild` and `remove_member`. Every step leaves the volume consistent, and the call can be repeated.
`into_dev` does not commit: the contents of an open batch are lost.

**If a commit fails,** the entire batch is lost, including calls that had already returned success. From then on
`changes_lost` returns true, and every operation that would commit returns `Io` until the volume is mounted
again. This ensures that data is never incorrectly reported as durable. `needs_remount` also returns true
if a single call failed in a way that leaves it unknown whether its data was written.

`grouped(class, cost, f)` combines several calls into one transaction that is applied completely or not at all. `f` must
return the error of any call that failed.

## 5. Files and directories

An `InodeRef` identifies a file by number and generation. If the number has been reused, calls
return `Stale`. `inode_ref` creates a reference from a number alone.

- **Names:** `lookup`, `create`, `create_open`, `mkdir`, `symlink`, `mknod`, `link`, `unlink`, `rmdir`,
  `rename` (with `RENAME_NOREPLACE`, `RENAME_EXCHANGE`), `readlink`, `parent_of`.
- **Listing:** `readdir(dir, cookie, limit)`. Passing the cookie of the last entry continues after it. Cookies
  remain valid while the directory is modified and across mounts. `readdir_visit` passes entries to a callback
  individually and does not build a list.
- **Attributes:** `getattr`, `setattr_with`, `truncate_setattr`; `get_xattr`, `set_xattr`,
  `list_xattr`, `remove_xattr` (values up to 1 MiB).
- **Open files:** a file deleted between `open` and `release` keeps its data until `release`.
- **Data:** `read_at`, `write_at`, `truncate`, `fallocate` (`FALLOC_KEEP_SIZE`, `FALLOC_PUNCH_HOLE`,
  `FALLOC_ZERO_RANGE`),
  `clone_range` (copies by sharing blocks), `dedupe_range` (shares the blocks of ranges that the caller
  has compared and found equal),
  `seek_data`, `seek_hole`, `set_compression`,
  `set_compress`, `compress_enabled`, `has_lz4_feature`.
- **Removing privileges on modification:** within `with_strip(strip, f)`, each change of data, size or owner
  also removes the set-ID bits and file capabilities in the same transaction.

## 6. Long-running calls

`write_at`, `clone_range` and `fallocate` process long ranges in steps, each of which is a separate transaction.
Writes use steps of at most 16 MiB (`WRITE_TXN_BLOCKS`).

- A write or clone that fails after the first step returns the number of bytes completed rather than an error. Always
  compare this number with the requested length, in particular inside `grouped`.
- `fallocate` cannot report partial completion. After an error, the first part of the range may have been processed.
  Repeating the call completes the operation.
- The caller must not modify the buffer while `write_at` is running, because the checksum would no longer match the data.

**Deferred space reclamation.** Deleting a file or subvolume takes effect immediately, while its blocks are released in
steps. `reclaim(budget)` performs some of these steps, and `reclaim_pending` reports whether any remain.
`reclaim_pending_before(n)` considers only files that were deleted before `next_file_number` was `n` and are not open. It
is intended for callers that wait for space without waiting indefinitely while other deletions continue. By default,
mounting, `sync` and the deletion itself (in a batch: the next `sync`) perform this work, and a call that finds
no free space releases what it needs. `fsync`, `commit_batch` and a full batch do not: callers that use only these
should call `reclaim` periodically, preferably in short steps from a separate thread. `MountOptions::defer_reclaim`
excludes this work from the mount. With `MountOptions::reclaim_on_request`, only
`reclaim` performs it, so that the duration of other calls depends only on the requested work. (`repair` and `receive`
are exempt, as is a file that grows again before its last truncate has completed.)

**Freed blocks are reported to the device** (`BlockDevice::discard`) during a later commit, and the
committing caller waits for this. `trim(from, to, min)` reports all free blocks, whatever the option says.
With `MountOptions::discards` set to `OnRequest`, only `discard_pending(ranges)`
reports them. At most 16,384 runs, and at most one eighth of the free space, are held back for this purpose; any further
blocks are reused without being reported.

**Full volumes can always be emptied:** regular modifications leave a reserve that is available to deletions.
`statfs` returns the total and used block counts and the generation.

## 7. Memory

- The tree node cache is limited by `MountOptions::cache_limit` (nodes, at most about 9 KiB each)
  and `cache_bytes`. Both can be changed while mounted.
- Free-space bitmaps are not included: 32 KiB for each GiB (each block group) that was
  written to or freed from. `MountOptions::bitmap_bytes` sets a limit, in which case some bitmaps are read again when
  needed. Without a limit they are released only when memory is short.
- Individual calls require additional memory that depends on the volume; for example, the first change after a
  snapshot copies more nodes. Systems with little memory should lower `reclaim_items_per_txn`.
- `NoMem` indicates insufficient memory and is never treated as corruption. `repair`, `scrub`, `rebuild`,
  `remove_member` and a mount can be repeated. A `check` that ran out of memory has `no_memory`
  set, and its result is not meaningful.
- Stack: mounting for writing, check and repair require more than the 16 KiB of a kernel thread, as
  do writes unless the engine is built with optimisation for speed. `stack_budget_tests.rs` contains the measured sizes
  (except for `repair`), and the tests fail if they increase.

## 8. Subvolumes and snapshots

A `Volume` operates on one subvolume at a time, selected with `select_subvol`. `snapshot(name, read_only)`
creates a snapshot of it; a writable snapshot is a clone. Related calls: `list_subvols`, `subvol_by_name`,
`set_default_subvol`, `delete_subvol`, `clear_basic`.

`snapshot`, `select_subvol` and `delete_subvol` commit immediately, including any preceding batched changes. The
selected subvolume, the default subvolume and a subvolume that is being sent cannot be deleted. A deleted subvolume
can no longer be opened, but `list_subvols` lists it as `deleting`, and its name becomes available only once
`reclaim` has released all of its space.

`root_in`, `lookup_in`, `getattr_in`, `readdir_in`, `read_at_in` and `readlink_in` read another subvolume
without selecting it. An `InodeRef` does not record its subvolume; the caller must keep track of it.
Only the selected subvolume can be modified, and the selection cannot be changed while files are open. A single mount
therefore cannot alternate writes between two subvolumes.

A **basic** subvolume (`WITH_BASIC`) remains readable by minimal readers such as boot loaders: its contents are never
compressed (`set_compression` and `MountOptions::compress` have no effect until `clear_basic`) or encrypted. A call that would make
the volume as a whole unreadable for such readers, for example one that converts it to a pool, returns `BasicSubvolume`.
Other subvolumes of the volume can be compressed or encrypted.

**Replication:** `send(snapshot, parent, options, sink)` writes a snapshot, or the changes
since `parent`, as a stream. `receive` creates a subvolume from it. `send_begin`, `send_step` and
`send_end` provide the same function incrementally. If a file cannot be read, both variants stop with an error, and
`send_failed_at` identifies the file. A backup should be considered verified only after it has been received.

## 9. Encryption

`crypt_create` creates an encrypted subvolume with a master key and 2 to 8 key slots, exactly one of which is
for a recovery key. The subvolume is initially locked.
`crypt_mount` unlocks and selects it, and `crypt_lock` discards the key. `crypt_add_slot`, `crypt_remove_slot`
and `crypt_list_slots` manage the keys. [`v1/ENCRYPTION.md`](v1/ENCRYPTION.md), sections 1 and 11, describes the scope of
the protection.

Snapshots of encrypted subvolumes are not supported yet, and `send` and `clone_range` reject them. The encryption has
not been reviewed by an independent party.

## 10. Pools

`format_pool(devices, &PoolShape, …)` creates a multi-device volume: single, two or three copies,
or RAID-Z with one or two parity blocks for data. `mount_pool` accepts the devices in any order. A `PoolError`
states exactly why a pool cannot be opened: missing members, two devices that are copies of each other,
or diverged members. `PoolError::reason()` returns the reason without the notes about unusable devices.

- `PoolOptions::degraded` permits writes while members are missing, provided that all data remains readable.
- A new member receives a share of subsequent writes. Existing data is not moved to it.
- `add_member`, `replace_member`, `remove_member` (in steps), `keep_member` (cancels a removal).
  A replaced device that is still connected remains in use for reads until the new device is complete, because it may hold
  the only valid copy of a block. `take_replaced` then returns it.
- `rebuild(budget)` resynchronises members that missed changes. `scrub` reads every copy and rewrites
  damaged ones. `lost_blocks` lists blocks without a valid copy on any member. **Both return `Ok` even if data was lost:**
  check `lost` and `unrecoverable` in their results.
- `members` returns the state of each member, and `on_member_failed` notifies the caller of a failure.

A device that fails while mounted is excluded, and operation continues if sufficient redundancy remains.

## 11. Check and repair

- `check` reads the complete volume without modifying it. The volume is consistent if `problems` is empty and
  `no_memory` is not set. `pending` and `notes` do not indicate errors. After 1000 problems, further ones are only counted
  (`suppressed`).
- `check_online_begin`, `check_online_step` (`&self`) and `check_online_end` run a resumable read-only metadata check
  of the last committed generation pinned in memory. Namespace and file data are not checked. Steps return `NoSpace` if
  space pressure revokes the pin, `NoMem` if pin memory bounds are exceeded, or `Invalid` if a state change (locking an
  unlocked encryption root, moving a chunk to another pool member, or the end of a rebuild) invalidates the pin.
- `repair(RepairOptions)` corrects what can be determined with certainty from the remaining data. Repairs that can lose
  data must be enabled explicitly: `raise_refcounts`, `trust_data`, `salvage`, `drop_tree`. The `RepairLog` records
  what was repaired, what was refused, and which files lost data. [`v1/REPAIR.md`](v1/REPAIR.md) describes each option.

If a drive has read errors, copy it to a healthy drive first and repair the copy.

## 12. Boot reader

`nxfs::engine::boot::BootVolume` is intended for boot loaders: `open`, `lookup`, `read`. It performs no allocation (the
caller provides a `BootScratch` work area of about 144 KiB) and never writes. It supports single-device volumes,
performs the same verification as the engine, and does not follow symbolic links. If `is_newest` is false, an
older commit is in use.

Paths are resolved in the default subvolume. For a boot menu with older systems, `next_subvolume` enumerates all
subvolumes, one per call, and `select` switches to another one. A `BootFile` belongs to the subvolume in which it was
found: `read` returns `Stale` if another one is selected.

If only the default subvolume cannot be opened, `open` still succeeds. `subvolume` and `lookup` then
return the reason as an error until another subvolume has been chosen with `select`.

`read` requests contiguous runs with `BlockDevice::read_blocks`, up to 16 MiB per call. Implement
this method if firmware calls are slow: the default implementation reads blocks individually. A contiguous 16 MiB
file requires about 20 calls; a compressed file requires one call for each 64 KiB.

## 13. Frontends with their own cache

The Linux kernel module accepts writes long before they reach the engine. `cached_room` returns how much
can still be accepted; the module accounts for eight blocks per page. `write_cached` and
`setattr_promised` may then use the space that other operations reserve for deletions, so that accepted data never fails
for lack of space.

## 14. Errors

A program that reads a damaged block receives an error, or valid data without any indication if a pool supplied another
copy. `Volume::take_fault` returns the damaged blocks encountered so far, each one once. Call it after `Corrupted` or
`Io` and at regular intervals, and log the result, as the FUSE daemon does.

`NxfsError::errno` returns the corresponding Linux error number. `Corrupted` indicates a checksum mismatch or a violation
of the format, `Io` a failure reported by the device. The distinction is important: after `Io`, the volume itself may be
intact and the fault may lie in the drive, the cable or the controller.
