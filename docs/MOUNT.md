# Command line and mount reference

`nxfs help` prints a summary of all commands, and `nxfs version` prints the installed version. This document describes
their behaviour, in particular the guarantees of a mounted volume. The library is documented in [`API.md`](API.md).

An image argument is a file, a block device, or the members of a pool as `a,b,c` in any order.
While a volume is open for writing, no other `nxfs` process can open it. A second `mount` waits up to two minutes for the
volume; other commands wait two seconds and then report that it is in use. This lock applies to NXFS programs on the same
computer; it does not protect the volume against other programs or other computers.
Some filesystems, network filesystems in particular, do not support locks. On these, concurrent access by a second
`nxfs` process is not prevented.

## 1. Durability

| Trigger | Guarantee |
|---|---|
| `fsync`, `fdatasync`, `fsync` of a directory | all preceding operations are on stable storage when the call returns |
| none | written after about 5 seconds, or `-o commit=N` (1 to 300). Changes through a memory map are written when the kernel writes them back, usually within 35 seconds |
| `-o dirsync` | directory operations (create, rename, delete …) immediately, data after the commit interval |
| `-o sync` | all operations immediately; slow |
| unmounting | all changes are written and the volume is marked as cleanly closed |

After a power failure the volume reflects its state at a single point in time: a later change is never present without
all earlier ones. No check is required before the next mount.

- **`sync` and `syncfs` do not reach NXFS.** Linux does not forward them to a FUSE filesystem in a form that this version
  supports. Use `fsync`, wait for the commit interval, or unmount.
- **If a commit fails,** all changes since the previous commit are lost. Every subsequent `fsync`, and every `close` of a
  file that was open for writing, returns `EIO` until the volume is mounted again. A successful `close` indicates that no
  commit has failed so far, not that the data is on stable storage.
- **Full volumes:** data written through a memory map (`mmap`) or with `-o writeback` is passed to NXFS with a delay. If no
  space is available at that point, `msync`, `fsync` or `close` returns `ENOSPC` or `EIO`.
- **`-o writeback`** allows the kernel to aggregate writes, which makes small writes several times faster. In return, data
  can remain in memory for about 35 seconds instead of 5 unless `fsync` is called.
  The kernel passes a change of the size (`ftruncate`) to NXFS before the data that is still in memory. After a power
  loss, a file that was not synchronised with `fsync` can therefore have its full size and contain zeros.

**Wait until `nxfs mount` has exited before disconnecting a drive.** `fusermount3 -u` returns earlier and cannot report a
failed final commit. Only `nxfs mount` reports it, with a message and its exit status.

If `nxfs mount` is terminated (Ctrl+C, `SIGTERM`, `SIGHUP`) while programs are still using the volume, it detaches the
mount, waits 5 seconds for them to finish, writes back open files for up to 20 seconds (2 seconds after a second signal),
and closes the volume. Data written by programs after that point is lost.

## 2. Mount options

`nxfs mount <IMG> <DIR> -o …`

| Option | Default | Description |
|---|---|---|
| `ro`, `rw` | `rw` | read-only or read-write mount |
| `commit=N` | 5 | seconds between commits, 1 to 300; cannot be combined with `sync` |
| `sync`, `dirsync` | off | see section 1 |
| `writeback` | off | see section 1 |
| `relatime`, `strictatime`, `noatime`, `nodiratime` | `relatime` | access time updates |
| `suid`, `dev`, `noexec` | `nosuid`, `nodev`, `exec` | as for other filesystems |
| `allow_other` | only if mounted by root | allow access by other users; `--allow-other` and `--no-allow-other` have the same purpose |
| `threads=N` | up to 4 | read worker threads, 1 to 16 |
| `attr_ttl=N` | 30 | seconds for which the kernel caches names and attributes, 0 to 300 |
| `negative_ttl=N` | 1 | seconds for which the kernel caches the absence of a name, 0 to 300 |
| `noinline` | off | store the data of small files in separate blocks |
| `compress` | off | compress new file writes with LZ4 (opposite: `nocompress`); refuses volumes without `--lz4` and encrypted subvolumes without `crypt create --lz4`. Data is tried in chunks of 64 KiB, and a chunk that does not become at least one 4 KiB block smaller is stored uncompressed; after such a chunk, increasing amounts of data are stored without a new attempt. Each write is compressed on its own, so a program that writes 4 KiB at a time saves space only together with `writeback`. Has no effect in a basic subvolume |
| `nodiscard` | off | do not report freed blocks to the device |
| `locality` | off | keep data and metadata in different halves of the device |
| `degraded` | off | pools: permit writes while members are missing |
| `part=DEV` | | pools with diverged members: continue with the part that contains this device. The first modification **permanently** discards changes that exist only on the other members |
| `control=PATH`, `nocontrol` | | see section 3 |
| `subvol=NAME` | default | mount the named subvolume or snapshot instead of the default (exact name match; cannot be combined with `subvolid=`) |
| `subvolid=N` | default | mount subvolume number `N` instead of the default (use for the unnamed initial subvolume `256` or names containing `,`) |

Most options also exist in their opposite form, for example `discard`, `inline`, `async` and `nosuid`; if both are given,
the last one applies. `--read-only` is equivalent to `-o ro`.

Read-only snapshots are mounted read-only for the kernel (`EROFS` on every modifying call) even without `-o ro`.
`--unlock <subvolume>` together with a key (`--key-file`, `--passphrase` or `--recovery-key`) mounts an encrypted
subvolume instead of the default one. If `-o subvol=` or `-o subvolid=` is also given, both must refer to the same
subvolume.

If a volume can only be mounted read-only although read-write access was requested, the mount reports this and the reason.

## 3. Operations on a mounted volume

`snapshot`, `subvols`, `delete-subvol` and `send` also work on a mounted volume: specify `--mount <DIR>` instead of the
image. They communicate with the running mount through a socket in `$XDG_RUNTIME_DIR/nxfs/` (for root, `/run/nxfs/` if
the variable is not set), accessible only to its owner and root. `snapshot --mount` snapshots the currently mounted
subvolume and includes every write that had completed beforehand. The space of deleted files is reclaimed first, which can
take some time after a large deletion; other programs are not blocked. `delete-subvol --mount` refuses to delete the
currently mounted subvolume (`EBUSY`) or the default subvolume (`EINVAL`).

If the kernel module has mounted the volume, `snapshot`, `subvols`, `delete-subvol` and `send` work in the same way, but
require root. `fsck --online` is not available there. Writers wait while a snapshot is created.

`fsck --online <DIR>` runs a read-only metadata check of the last committed generation on a mounted volume (namespace
and file data are not checked). It yields to writers and stops cleanly if the volume is unmounted or runs out of space.

`fsck` (full check), `repair` and all other commands that open a volume require an unmounted volume.

## 4. Differences from other filesystems

- `O_TMPFILE` is not supported. Programs fall back to regular temporary files.
- `copy_file_range`, and therefore `cp`, shares blocks instead of copying them where possible.
- Searching for holes in a file that is open for writing first writes back its cached pages. As a result, `tar`
  can report "file changed as we read it".
- Space is reclaimed incrementally in the background after a deletion, and `df` reflects it with a short delay.
- Quotas are not supported.
- `nxfs grow` enlarges an unmounted volume. Volumes cannot be shrunk; members can be added to and removed from a pool.

## 5. Check and repair

1. `nxfs fsck <IMG>` is read-only and is the recommended first step whenever a problem is suspected.
2. If the drive has read errors, copy it to a healthy drive and continue with the copy.
3. `nxfs repair <IMG>` corrects what can be determined with certainty. It reports all other findings together with the
   option that would permit the repair: `--raise-refcounts`, `--trust-data`, `--salvage`, `--drop-tree=<number>`. Each of
   these can lose data or conceal a loss; [`v1/REPAIR.md`](v1/REPAIR.md) describes the consequences.

For pools, `scrub` reads all copies and repairs damaged ones, `members` displays the state, `rebuild` resynchronises
members that missed changes, and `replace`, `add`, `remove` and `keep` change the composition of the pool. All of these
require an unmounted pool.

Setting `NXFS_FUSE_STATS=1` in the environment of `nxfs mount` prints statistics for all operations on exit.

While a volume is mounted, the daemon logs a line (to standard error or the journal) for each damaged block that is
accessed, at most 20 per minute: `nxfs: WARNING: block 1234, a node of tree 256, is damaged`. If the device reported an
error, the line ends with `cannot be read`; if a mirror or RAID-Z supplied a valid copy, with `has a bad copy; another one
was read`. In these cases run `nxfs scrub` on a pool, or `nxfs fsck`, which lists the affected files.

## 6. Limitations of this version

- **Salvage** (`repair --salvage`) requires free space for a new tree of the damaged subvolume. If there is
  none, it stops with "no space" and leaves the volume unchanged. It cannot recover an encrypted subvolume with
  a damaged node, and it cannot rebuild the internal trees of the volume (extents, block groups and checksums).
  Use a mirror or RAID-Z, and keep a second copy, to protect against such damage.
- **`repair` memory use:** it holds the complete extent tree and the items of one subvolume at a time in memory.
- **Encrypted subvolumes** do not support snapshots, send, receive or file clones.
  Decrypted data is held in the page cache like any other data; use encrypted swap. An attacker with write access to
  the locked drive can restore an older state of the whole subvolume without being detected. The encryption has not been
  reviewed by an independent party.
- **Full volumes:** deletions, writes to space reserved with `fallocate`, and changes to permissions, owners and times
  succeed. Writes to reserved space need metadata blocks where they split an extent, and the reserve for these is limited:
  on a completely full volume they can fail as well after many single blocks in random order (several hundred on a volume
  of 128 MiB). The
  value of an extended attribute of at most 1024 bytes can be replaced by one that is not longer. Other
  modifications, such as new attributes, can fail with "no space". In a subvolume with snapshots, deletions and changes
  to permissions can also fail with "no space", because the snapshots still reference the data. In that case delete a
  snapshot (`nxfs delete-subvol`), which always succeeds. Once the last snapshot has been deleted, all of these succeed
  again.
- **A `chown` by root that changes neither owner nor group** (`-1, -1`) retains the set-user-ID and set-group-ID
  bits, because NXFS cannot distinguish this request from others that must retain them.
- **Pools on image files** stop all modifications until the next mount if the disk that holds *any* of the images
  is full. "No space" is not treated as a member failure, even with `-o degraded`. Data already confirmed by `fsync`
  is safe. Preallocate the images at their full size (`fallocate`), or use whole drives.
- **Modifications are serialised.** Reads from several programs run in parallel; writes wait for each other.
- **NFS export:** a volume that the kernel module has mounted has been exported over NFS 3 and 4.2 to a client on the
  same machine, in a virtual machine only. The export of a FUSE mount has not been tested.
