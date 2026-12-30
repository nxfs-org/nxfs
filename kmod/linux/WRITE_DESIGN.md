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

A plain mount is read-only, and writing needs `-o rw`, for as long as the module
is an experimental preview.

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

Per inode (`struct nxfs_inode_info`): `wb_sem` (section 3), `dirty_pages` (for
`i_blocks`), `core_size` (the size the core knows), `pinned_open` (removed, but
open), `blocks_shrinking` (the core still frees the end of a truncated file),
`flush_on_close`.

## 3. Locks

From the outside to the inside:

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
`O_DIRECT` is refused: copy-on-write and checksums need pages that do not
change meanwhile.

### 4.2 Writeback

`nxfs_writepages()` collects pages that follow each other into runs of up to
1 MiB, *copies* them, and gives each run to the core as one `nxfs_k_write()`.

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

`nxfs_setattr()` with a size: `invalidate_lock` and `wb_sem` exclusively, then
the core, then `truncate_setsize()`. The core frees the end of a large file in
steps, after the call. Closing a file that was cut to zero starts its writeback,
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
  the commit the worker reclaims removed files in up to 16 steps, and comes back
  after a quarter of a second if some are left.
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

`fail_write_after`, `fail_flush_after`, `fail_bio_after`, `fail_charge`,
`fail_large_alloc`, `panic_after`, `panic_null` and `no_stack` are module
parameters that cause these cases in tests.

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
- **Stack.** `nxfs_run_work()` calls the core where it is if 13.5 KiB of the
  stack are left (`NXFS_CALL_STACK`) and the task is not in memory reclaim;
  otherwise on the worker. `src/engine/stack_budget_tests.rs` measures the calls.
  A reading call can come from a page fault deep inside another subsystem. It
  needs 10.5 KiB (`NXFS_READ_STACK`), and moves to the workqueue `nxfs_call_wq` if
  they are not there. In the test suites, on a virtual disk, changing calls used
  up to 10.5 KiB and reading calls up to 5.8 KiB, with the block layer
  (`NXFS_STACK_USE`); the rest is for the longer path to a real drive.
  `core/build-kernel-obj.sh` refuses an object in which a
  single function takes more than 3 KiB.
- The node cache has no shrinker. Its size is fixed at the mount and does not
  shrink when the system runs out of memory.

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
| An encrypted default subvolume | the engine: `ENOKEY` |
| `O_DIRECT`, swap files | no `direct_IO`, `swap_activate` or `bmap` in `nxfs_aops` |
| Export over NFS | no `s_export_op` |
| `RENAME_WHITEOUT` and unknown flags | `nxfs_rename()`: `EINVAL` |
| `fallocate` | `nxfs_fallocate_unsup()`: `EOPNOTSUPP` |
| `FICLONE` | no `remap_file_range` |
| Writing `nex.*` attributes | `EPERM` |

## 12. When `fallocate`, `SEEK_*` and `FICLONE` are added

The engine has them. What the shim must do:

- Hold `i_rwsem` and `invalidate_lock` exclusively, wait for `O_DIRECT` users of
  the pages, write back the range, and take the pages out of the cache only after
  the core has done its part. `page_mkwrite` already waits for `invalidate_lock`.
- Work in pieces, for example 16 MiB, each with its own space promised: one
  transaction over a whole file could need more than any reserve.
- `SEEK_DATA` and `SEEK_HOLE` must know the dirty pages, or write them back
  first.
- `FICLONE` needs both files written back, and their locks in the order that
  `lock_two_nondirectories()` gives.
