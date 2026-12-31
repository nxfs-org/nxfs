# NXFS kernel module: design of the write path

This document describes the current implementation. `README.md` says what the module can do,
`TODO.md` what is open, and [`docs/v1/`](../../docs/v1/) what is on the disk.
Function names without a file are in `shim/nxfs_shim.c`.

## 1. Parts

- **The core** (`core/`, `nxfs_kmod.h`) is the engine that the FUSE program uses,
  as a static library. It alone knows the format, places blocks, and makes
  transactions and commits. It has no thread and no lock of its own.
- **The shim** (`shim/`) is C. It knows the VFS, the page cache and the block
  layer, and nothing about the format.
- The shim calls `nxfs_k_*`. The core calls `nxfs_c_*`: read, write, flush and
  discard blocks, read a block early, allocate and free, `crc32c`, enter and
  leave a call, and stop with a message.
- An inode is named by its number in every call. An error is a negative `errno`.

A mount is writable unless `-o ro` is given, as with other Linux filesystems.

## 2. State

Per mount (`struct nxfs_sb_info`):

| Field | Meaning |
|---|---|
| `core`, `lock` | The mounted volume, and the mutex around every call of the core. |
| `writable`, `aborted`, `frozen` | May changes be made; has a commit failed; is the file system frozen. |
| `change_seq` | Counts changing calls. Attributes read from the core are current while it has not moved. |
| `space` | The space that is promised and not used yet (section 5). |
| `times_short` | The last commit did not make room for access times. |
| `wb_reserve`, `wb_reserve_lock` | A writeback run of 128 KiB for when there is no memory. |
| `wq`, `commit_work` | One worker with a fresh stack; the periodic commit. |
| `discard_work` | With the option `discard`: reports blocks that commits have freed to the device, eight ranges at a time, after the commit and outside of it. |
| `call_wq`, `stack_wq` | For tasks that have little stack left: reading calls; I/O and allocations of the core (section 8). |
| `snapshot_lock` | One snapshot at a time (section 13). |
| `gone`, `gone_work` | The device was removed: every call fails, and the core is shut down. |
| `shrinker`, `cache_nodes` | Per-mount shrinker for clean tree nodes, and their last count. |

Per inode (`struct nxfs_inode_info`): `wb_sem` (section 3), `dirty_pages` (for
`i_blocks`), `core_size` (the size the core knows), `pinned_open` (removed, but
open), `blocks_shrinking` (the core still frees the end of a truncated file),
`flush_on_close`.

## 3. Locks

From the outside to the inside (`snapshot_lock` is taken before all of them):

1. `s_umount`
2. `sb_start_write()` or `sb_start_pagefault()`
3. `i_rwsem`, in the order of the VFS
4. `invalidate_lock` of the mapping
5. `wb_sem` of the inode
6. `wb_reserve_lock`, if that run is used
7. folio lock
8. `sbi->lock`
9. the spinlocks of `space`, of the inode, of the device writes

- `sbi->lock` is taken with `nxfs_lock()`, which also forbids allocations to
  enter a file system. No data is copied from or to a user under it: that could
  fault, and a fault needs locks further out.
- `writepages` holds `wb_sem` shared. A change of the size holds it exclusively
  from before the call of the core until the page cache is cut. So the core can
  go first, and a truncate that fails leaves both sides as they were.
- `nxfs_make_room()` waits for writeback of any inode. Its caller holds no folio
  lock, `invalidate_lock` or `wb_sem`. A freeze holds `s_umount` while it waits
  for page faults, so `nxfs_flush_all()` only tries that lock, and without it
  flushes the inodes one by one.

The write suites, except the one for metadata, check at their end that the lock
checker of the kernel, if it has one, is still on.

## 4. File data

### 4.1 Writing

`write(2)` copies into the page cache. Before a page becomes dirty, its space is
promised (section 5). `folio->private` has a bit for each page that holds such a
promise. `PG_checked` says that all pages of the folio have to be written (page
migration keeps that flag; it drops `PG_owner_2`). Folios may have up to 64 KiB. A large write
that finds no room is tried again page by page, so that a volume can be filled
up completely.

`O_SYNC`, `sync` mounts and `IOCB_DSYNC` write back and `fsync` after the copy.
`O_DIRECT` goes through the page cache as well, because copy-on-write and
checksums need pages that do not change meanwhile. A write then waits for its
writeback and for all writes to the device that were sent until then
(`nxfs_io_wait_sent()`), returns their error, and drops the pages
(`nxfs_write_through()`). It is durable after `fsync`, as with other filesystems.
The data of a small file is stored in the tree: it reaches the device with the next
commit, which also reports an error of the device.
Without `O_DIRECT` only the commit waits for the device: an error of the device
then ends the mount (section 7), and the next `fsync` reports it.

### 4.2 Writeback

`nxfs_writepages()` collects pages into runs of up to 1 MiB, *copies* them, and
gives each run to the core. The pages of a run are in ascending order, but need
not follow each other: those that do are one piece. `nxfs_k_write_pieces()` writes
as many pieces in one transaction as it can, up to 64, to blocks that follow each
other on the device. This is what makes random writes fast. It takes only pieces
of whole blocks inside the file, and none that replace preallocated blocks or that
would be compressed; the others are written one by one, as by `nxfs_k_write()`.

- The copy is why a page may be stored to again at once: no task waits for stable
  pages. The promise moves from the folio to the run, under the folio lock, so
  a page that is written again meanwhile gets a promise of its own.
- The folio stays under writeback until the core has all of it.
- Every write carries the three times of the inode in the same transaction.
- A run that fails is lost, as on other file systems. The error is recorded in
  the mapping *before* `folio_end_writeback()`: any task that waited for the page sees
  it at the next `fsync`.
- Two tasks may write the same file. Both take pages in ascending order, and only
  `WB_SYNC_ALL`, which does not wrap around, waits: there is no cycle.
- `writeback_iter()` of Linux 7.0 does not wrap around for `range_cyclic`. The
  runs depend on it. Check this for every other kernel version.

### 4.3 The end of the file

Bytes behind the end of the file, in its last page, must never come up when the
file grows. A store through a mapping can put some there at any time. So

- writeback zeroes them in the page, after the page was write-protected;
- every way to make the file longer zeroes them before the size changes
  (`nxfs_zero_past()`; `pagecache_isize_extended()` does nothing when a block is
  as large as a page).

From the zeroing to the new size no page fault may let a store in. A write that
starts in the last page holds the lock of that folio all the time, one that starts
in a later page holds `invalidate_lock`. The page is write-protected first.
`page_mkwrite` does *not* zero: a fault that has read the old size and is then
delayed would wipe what another thread has stored behind a longer end.

### 4.4 A new size

A crash must not leave a file whose size is there and whose data is not. The size of
the core moves with the data, but `truncate`, `fallocate` and a clone set it at once.
Therefore they first write the pages between the size of the core and the new size
(`nxfs_data_before_size()`), before they take any lock that writeback needs.

`nxfs_setattr()` with a size: `invalidate_lock` and `wb_sem` exclusively, then
the core, then `truncate_setsize()`. The core frees the end of a large file in
steps, after the call; `FIEMAP` does not show what is left. Closing a file that was cut to zero starts its writeback,
and a rename over a file waits for the data of the new one, and fails if that
could not be written. So programs that replace a file without `fsync` do not
leave an empty one.

### 4.5 Shared mappings

`.mmap_prepare` installs `page_mkwrite`. It takes `invalidate_lock` shared and
the folio lock, promises the space, and marks the page dirty before
`sb_end_pagefault()`, so that a freeze does not miss it. Without room it drops
both locks, makes room and starts again; if there is none, the store gets
`SIGBUS`.

- A task that is killed while it waits gets `VM_FAULT_SIGBUS`, too. With
  `VM_FAULT_NOPAGE` a fault that comes from the kernel would repeat indefinitely.
- One kind of page is dirty without a promise: a driver had pinned it (for
  example `O_DIRECT` from another disk into the mapping) and marks it dirty after
  it was written back. Its data is written like any other, from the reserve if
  need be.
- A forced read-only remount (sysrq-u) can lose one store that was past
  `nxfs_check_writable()` at that moment. The kernel gives no way to wait for it.

## 5. Space

**A write that succeeds does not run out of space later.** The core only knows
what it was given, so the shim counts what is still to come
(`shim/nxfs_space.h`) and admits only what fits into `nxfs_k_room()`: what
ordinary writes can use, less what the open batch needs for its commit.

- **A dirty page counts as eight blocks** (`NXFS_PAGE_CHARGE`). When a snapshot
  holds the old tree, a page can take its data block, a copy of the leaf that
  maps it, a copy of the leaf with the inode, one more leaf if the first was
  full, and a block for the first bytes of the file if they stood in the tree.
  Upper nodes, checksums and extent items are a small part of a block for each
  page, unless the tree is very thin; three blocks are for them.
  `src/engine/review10_tests.rs` measures it: about four at most in each case tried.
- **A changing call counts as 80 blocks** (`NXFS_CALL_CHARGE`), reserved before
  it looks for room, so that no page can take them.
- **Near the limit** a writer writes back its own pages, then all pages, commits
  and reclaims, for as long as that helps (`nxfs_make_room()`). Pages that are
  written count as what they really took. The high charge therefore costs time
  there, and no space.
- **A write into space reserved with `fallocate`** does not fail on a full
  volume: `nxfs_write_reserved()` asks the core whether all blocks of the page
  are reserved (`nxfs_k_write_is_reserved()`), accepts the page without room, and
  waits until it is written. The core uses its reserve for the tree nodes. That
  is limited: many scattered single pages, each of which splits an extent, can
  use it up (some 770 on a volume of 128 MiB), and then a write gets `ENOSPC`
  after all. A refused
  write leaves neither its data nor its size behind. Whether the page was lost is
  told by `lost_runs`, not by the errors that the mapping keeps for `fsync`. The
  folio is written back first, because one that a mapping has made dirty is
  written as a whole; if a driver has it pinned, the write gets `ENOSPC`. A
  store through a shared mapping cannot wait for that: it gets `SIGBUS` there,
  as in section 4.5. A second write to the same block is copy-on-write, and
  needs space like any other.
- **A call that frees something** goes on to the core even if pages of others
  stay all the time: a full volume must let files go. Any other gets `ENOSPC`.
- **If the estimate is wrong after all**, `nxfs_do_write_run()` commits, then
  sets `NXFS_K_WRITE_PROMISED`, which lets the core use what is kept for deletions, then
  tries smaller pieces.
- **Reclaim** can first take space, because it copies nodes that a snapshot
  shares. It counts as four calls and does not run while that could take the
  space of dirty pages. With room for 1,024 calls (320 MiB) one step may take
  2,048 items.
- **Access times on a full volume** are stored only in space that is not needed
  otherwise: one commit is tried for all inodes, and after it, with too little room,
  they are dropped without an error. The times of a changed file may use the
  reserve.
- `statfs` takes the dirty pages off the free blocks.

`test/space-model.c` runs the account on the host, with many threads.

## 6. Commits

Changes collect in one batch of the core. What ends a batch:

- **The timer**: `commit=` seconds after the first change (5 by default). After
  the commit the worker reclaims removed files in up to 16 steps. If some are
  left, it comes back after four times the time it took, at most a quarter of a
  second, also while other changes are being made.
- **`syncfs`** and `sync`: commit now. Without `wait` only the timer is moved.
- **`fsync`**: write back the range, write the inode if needed, then
  `nxfs_k_fsync()`. `fdatasync` leaves out changes of the times.
- **16,384 events** in the batch: the core commits before the next change. This
  bounds the memory of a batch.
- **Freeze**: stop the timer, commit. The volume on the device is then
  complete. Thaw starts the timer again.
- **Remount to read-only**: write everything, and fail if there is no room for it
  (after a failed commit the mount is read-only already). **To
  read-write**: `EIO` after a failed commit, `EACCES` on a device that is
  read-only.
- **Unmount**: commit, reclaim a little, mark the volume clean.

The workqueue is not freezable: a freeze or an unmount waits for its work, and
would hang if the power management had stopped it first.

**Order on the device.** A commit is its blocks, a flush, the commit slot, a
flush. `nxfs_io_flush()` waits until every write sent before it is complete and
then flushes the device, so a slot cannot reach the disk before the blocks it
points to. There is no `REQ_FUA`: the crash tests of the engine model plain
writes and flushes.

## 7. Errors

- **A commit that fails** loses the batch. The mount turns read-only
  (`nxfs_abort_sb()`), reading goes on with what is there. From then on *every*
  `fsync` of *every* file returns `EIO`, until the volume is mounted again.
  `syncfs` returns it once for each open file, because Linux does not call
  `sync_fs` on a read-only file system.
- **A write the device refuses** is noticed at the next flush, because no task
  waits for single writes. That flush fails, and so does the commit.
- **Background writeback** of data or inodes records its error in the mapping,
  so that the next `fsync` reports it.
- **The device is removed** (`nxfs_device_gone()`). From then on every read, write,
  change and sync fails; names, attributes and mapped pages that are in the cache can
  still be seen. The driver
  calls this, and I/O on its way can end only after it has gone on, so it does not
  wait for `sbi->lock`: `gone_work` shuts the core down later. Everything that was
  committed is there when the device is back and mounted again.
- **A panic in the core** ends the call, not the task. The task holds
  `sbi->lock`, so killing it would block every other user of the volume until a
  reboot. Each entry point of the core runs inside `nxfs_c_try()`, which records
  its place on the stack; `nxfs_c_panic()` logs the position and a call trace and
  returns there (`shim/nxfs_try.S`). The call reports `EIO`, the handle is marked
  dead, and the core refuses every later call on it. `nxfs_unlock()` then turns
  the mount read-only in the same way as after a failed commit.
  - Nothing of the running batch reaches the disk after the panic: writes that
    were not yet sent are dropped (`nxfs_io_drop()`). The volume is in the same
    state as after a power loss, and can be mounted again at once.
  - No destructor runs for the abandoned stack frames, and a dead handle is not
    freed. That memory is lost until a reboot. No lock and no request to the
    device is lost: a panic can start only in Rust code or in `nxfs_c_alloc()`,
    and all other functions of the shim have finished when they return to it.
  - Integer overflow in the core is a panic too (`overflow-checks`), so a wrong
    calculation is not written to the disk.

`fail_write_after`, `fail_flush_after`, `fail_bio_after`, `fail_copy_every`,
`fail_charge`, `fail_large_alloc`, `panic_after`, `panic_null`, `no_stack` and
`low_stack` are module parameters that cause these cases in tests.

## 8. Memory and stack

- Between the first and the last step of a transaction no allocation may fail:
  half a transaction cannot be taken back. `nxfs_c_enter_ctx(1)` marks a changing
  call, and the allocations inside use `GFP_NOFS | __GFP_NOFAIL`. A larger one
  than a page uses `kvmalloc()` with `GFP_KERNEL` under `PF_MEMALLOC_NOFS`,
  because only then can it fall back to `vmalloc()`.
- An allocation over 4 MiB may fail. Nothing in a transaction asks for so much:
  what a user can make large (names, attributes, ACLs, link targets) has limits,
  and a batch is bounded.
- In reading calls every allocation may fail, and gives `ENOMEM`.
- The worker does not run with `PF_MEMALLOC`. Such a task takes the emergency
  reserves instead of reclaiming clean pages, and one batch can be larger than
  they are.
- Writeback does not depend on memory: without any, it uses `wb_reserve`, and
  device writes wait for those on their way and go out from the caller's memory.
- The cache of clean tree nodes takes 1/64 of the memory, 4 to 128 MiB.
- **Stack.** `core/stack-depth.py` calculates the deepest path of calls in the core
  from its object, and `core/build-kernel-obj.sh` refuses one that needs more than
  14 KiB, or 8 KiB for a reading call. These are upper bounds: some of the paths are
  not possible in the module. In the test suites, on a virtual disk, changing calls
  used up to 11.4 KiB and reading calls up to 5.8 KiB, with the block layer
  (`NXFS_STACK_USE`).
  - `nxfs_run_work()` calls the core where it is if 14.5 KiB of the stack are left
    (`NXFS_CALL_STACK`) and the task is not in memory reclaim; otherwise on the
    worker.
  - A reading call can come from a page fault deep inside another subsystem. It
    needs 10.5 KiB (`NXFS_READ_STACK`), and moves to the workqueue `call_wq` of
    the mount if they are not there.
  - What the core calls has no such bound: the block layer with the driver of the
    device, and memory reclaim. If the core has left less than 5 KiB
    (`NXFS_IO_STACK`), I/O and allocations go to `stack_wq`, and the core waits.
    That takes up to 1.9 KiB, which the script counts. What runs there waits for
    nothing of this mount but writes that are on their way. Each mount has its own
    two queues, because a mount on a loop device can wait for the one that has its file,
    and a reading call can wait for its own I/O.
  - Workers take over `PF_MEMALLOC_NOFS` and `PF_MEMALLOC_NOIO` from the caller.
  - The script also refuses a function that takes more than 3 KiB, one that calls
    itself, also through others, and is not known to stop, and a sort of the standard
    library, which recurses with the number of items (the engine has a heap sort in
    `src/engine/sort.rs`).
  - `src/engine/stack_budget_tests.rs` measures the calls outside of the kernel.
- The node cache has a per-mount shrinker (`shrinker_alloc()` / `shrinker_register()`).
  `nxfs_shrink_count()` and `nxfs_shrink_scan()` return immediately without
  `__GFP_FS`. `nxfs_shrink_count()` reads `sbi->cache_nodes`, updated under
  `sbi->lock`. `nxfs_shrink_scan()` uses `mutex_trylock(&sbi->lock)`, saves
  `PF_MEMALLOC_NOFS`, and calls `nxfs_k_shrink_cache()` through
  `nxfs_c_try_direct()` so it runs on the caller's stack without queuing work,
  allocating memory, or dropping uncommitted nodes. `nxfs_put_super()` calls
  `shrinker_free()` before tearing down `commit_work` or the core.
  So any node may have to be read again. Within a change that was accepted this
  must not fail for lack of memory: `nxfs_write_inode()` and `nxfs_refresh_dir()`
  use `nxfs_k_getattr_changing()`, whose small allocations wait.

## 9. Names, attributes, open files

- **Files that are removed while open.** `nxfs_pin()` tells the core before an
  `unlink` or `rename` that the inode is in use. The core keeps it, on a list on
  the disk, until `evict_inode`. After a crash the next mount that writes
  finishes the removal.
- **The times belong to the VFS inode.** Calls that change names set them under
  the same `sbi->lock` as the core call, and `write_inode` reads them under it, so
  the core never gets older ones. All changes use the coarse clock, as
  `current_time()` does. The core never writes access times by itself.
- **A new inode** is allocated before the core makes the file. The other way
  round, a lack of memory would leave a file that had not been reported to the caller.
- **An ACL and the mode** it implies are changed in one transaction.
- **Security labels of new inodes** (`security_inode_init_security()`) are
  obtained before `sbi->lock` is taken, after `new_inode()` initializes
  `i_mode`, `i_uid` and `i_gid` (including `S_ISGID` inheritance). The
  resulting `security.*` attributes are staged with `nxfs_k_next_xattrs()` and
  stored in the same transaction as creation (and any ACLs) for regular files,
  directories, symbolic links and special files.
- **`getattr`** does not ask the core, except for the blocks of a file whose end
  is still being freed.

## 10. Device reads and writes (`shim/nxfs_io.c`)

- `nxfs_io_write()` copies the blocks, joins neighbours and returns. The copies
  may take 1/64 of the memory, at most 32 MiB.
- A read, write or discard of a block whose write is on its way waits for that
  write (`nxfs_io_settle()`).
- **Read-ahead does not hold `sbi->lock` while the device reads.** The core says
  where the blocks are and what their checksums must be (`nxfs_k_map()`); a
  workqueue compares them. A block may have been freed and written anew
  meanwhile. Then the checksum differs, the folio stays "not up to date", and the
  VFS reads it again through `nxfs_read_folio()`, under the lock. Only that second
  read may report damage.
- When tree nodes are read one behind the other, 32 blocks are read at
  once. Behind a long run of data the next checksum leaves are read in the
  background. A block read early is used once, and forgotten when it is written
  or discarded.
- The core uses the `crc32c`, `memcpy` and friends of the kernel.
  `compiler_builtins` has slower ones; `build-kernel-obj.sh` renames them and
  fails if one is left.

## 11. What is refused, and where

| What | Where |
|---|---|
| Pools | `nxfs_k_mount_ex()`: `EOPNOTSUPP` |
| An encrypted subvolume | the engine: `ENOKEY` |
| A second mount, or a remount, with another subvolume | `nxfs_check_subvol()`: `EBUSY`. `get_tree_bdev()` returns the superblock that is there for the device, whatever the options say |
| Swap files | no `swap_activate` or `bmap` in `nxfs_aops` |
| A file handle of another subvolume, or of a file that was deleted | `nxfs_fh_to_dentry()`: `ESTALE` |
| Unknown flags of `renameat2` | `nxfs_rename()`: `EINVAL` |
| `fallocate` (unsupported modes) | `nxfs_fallocate()`: `EOPNOTSUPP` |
| Writing `nex.*` attributes | `EPERM` |

## 12. `fallocate`, `SEEK_*`, `FICLONE` and `FIDEDUPERANGE`

Implemented in `nxfs_fallocate()`, `nxfs_llseek()`, and
`nxfs_remap_file_range()` over `nxfs_k_fallocate()`, `nxfs_k_seek()`,
`nxfs_k_clone_range()`, and `nxfs_k_dedupe_range()`:

- `nxfs_fallocate()` supports default preallocation, `KEEP_SIZE`,
  `PUNCH_HOLE | KEEP_SIZE`, and `ZERO_RANGE` (with or without `KEEP_SIZE`).
  It checks `s_maxbytes`, `inode_newsize_ok()` (when growing), strips
  privileges with `file_remove_privs()`, waits for `inode_dio_wait()`, and
  processes the range in pieces of at most 16 MiB (`NXFS_K_RANGE_MAX`). A punch
  passes a hole in front of a piece in the same call, whatever its length is
  (`nxfs_range_step()`); `FICLONE` does so with a hole that both files have.
  Intermediate pieces of a growing call carry `NXFS_K_FALLOC_KEEP_SIZE` so an
  early failure does not leave `i_size` partially extended. Each piece reserves
  its own space through `nxfs_reserve_calls()` (`frees = true` for
  `PUNCH_HOLE`, `false` otherwise). For `PUNCH_HOLE` and `ZERO_RANGE`, shared
  PTEs covering full 64 KiB folios are unmapped and flushed under exclusive
  `invalidate_lock`, then `wb_sem` is taken exclusively around the core call
  and `nxfs_drop_cached()` evicts the pages after it, also after an error: the
  core can have done the first steps, and then the attributes are read again.
- `nxfs_llseek()` handles `SEEK_DATA` and `SEEK_HOLE` under
  `inode_lock_shared()`, flushing dirty or writeback pages from
  `round_down(offset, PAGE_SIZE)` to `LLONG_MAX` before calling `nxfs_k_seek()`.
- `nxfs_remap_file_range()` implements `FICLONE` and `FICLONERANGE` (and
  `copy_file_range` sharing via `REMAP_FILE_CAN_SHORTEN`). It locks both inodes with `lock_two_nondirectories()`,
  validates with `generic_remap_file_range_prep()`, and processes pieces of at
  most 16 MiB. Each piece reserves space, locks both mappings with
  `filemap_invalidate_lock_two()`, unmaps and flushes full 64 KiB folios on
  both mappings, holds the destination `wb_sem` exclusively, calls
  `nxfs_k_clone_range()` (which temporarily disables `client_keeps_times` so
  copied fallback writes update timestamps), grows `i_size` via
  `nxfs_close_last_folio()` if needed, and evicts the destination pages with
  `nxfs_drop_cached()`, also after an error. A folio that cannot be
  invalidated is removed from the mapping as a whole.
- `FIDEDUPERANGE` takes the same path, with these differences. The two ranges are
  compared piece by piece by `generic_remap_file_range_prep()`, while both
  `invalidate_lock`s are held and after the pages were unmapped and written: no
  store can change them between the comparison and the end of the core call. The
  core compares the checksums of the blocks as well, or their data where one side
  is compressed, because a page that a driver writes to can differ from the
  device. Times, privileges and `i_version` of the destination do not change, and
  its pages stay in the cache. Data that cannot be shared (compressed or inline
  data of the source) stays as it is and counts as done. If a later piece differs,
  the answer is "differs" for the whole range, because the VFS reports the full
  length for every other answer; the pieces before it are shared by then.

## 13. Snapshots of the mounted volume

`nxfs_snapshot()` writes back what is dirty, freezes the file system
(`freeze_super()`, as `fsfreeze` does), calls `nxfs_k_snapshot()`, and thaws it.

- **Why it is frozen.** A page that is dirty has been promised space on the
  state before the snapshot. A block reserved with `fallocate` belongs to the
  file alone until then, and the page is written into it without needing space
  (section 5). After the snapshot the block is shared, and the same write needs
  a new one. While the volume is frozen no page is dirty and none becomes so, so
  the promise and the snapshot cannot meet. It also makes the snapshot contain
  every write that had returned, and every store through a mapping.
- **Most of the data is written before the freeze**, while the other programs
  continue. They wait only for what became dirty since, and for the commit.
- **Lost data:** if the data or the times of some file could not be written, the
  call fails with `EIO` and creates nothing (`s_wb_err`, as for `syncfs`). This is
  reported once.
- **Pinned pages** (section 4.5) can become dirty after the thaw without a promise, as
  after any other writeback. The snapshot does not have what a device stores there
  later, and that write needs new blocks.
- **`ENOSPC`:** one more attempt, after a commit and reclaim outside of the
  freeze.
- **`fsfreeze`:** the call waits until the volume is thawed, as any write does.
- **Deletion** (`nxfs_ioc_delete()`) is an ordinary changing call. The space comes
  back in steps with the next commits. The mounted and the default subvolume are
  refused by the core.
- **The list** is read in groups of 32 with the lock released in between, so
  that a volume with many snapshots does not block others.

## 14. The stream of a snapshot

`NXFS_IOC_SEND` returns a descriptor of its own (`nxfs_send_fops`). Each `read()` that
needs more takes the lock of the volume for one step of the core
(`nxfs_k_send_read()`), which makes about 128 KiB, or compares at most 4096 blocks and
items that give no record (`Work` in `send/diff.rs`). The rest is copied from a buffer
without the lock.

- **Between two steps** the core keeps only keys, counters and the checksum of the
  stream, no nodes and no block numbers. The volume can be changed, committed and
  reclaimed as always.
- **The snapshot and its parent** cannot be deleted meanwhile (`EBUSY`). The descriptor
  holds the file that the call was made on, and thus the mount: `umount` returns
  `EBUSY` until it is closed.
- **An error** ends the stream, and every later read returns it as well. The log names
  the file, of a long path the end. A stream without its last record is refused by `receive`.
