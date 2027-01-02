# Changes

## 1.0.1-alpha (2 January 2027)

This version corrects faults in the kernel module and in the check, and adds functions to
the FUSE program and to the kernel module. The on-disk format is unchanged: volumes and
backup streams can be exchanged with 1.0.0-alpha in both directions. 1.0.0-alpha keeps the
attributes "immutable" and "append only" of a file, but does not enforce them.

NXFS remains alpha software. The kernel module remains an experimental preview for virtual
machines.

### Corrected faults

Kernel module:

- Under heavy load, the kernel stack could overflow, which stops the system. The build now
  determines the greatest stack depth of every call and refuses an object that exceeds the
  limit.
- After a loss of power, a file that had been extended could have its new size with zeros
  in place of the data written last.

All interfaces:

- If the space records of a volume were damaged, a writable mount could overwrite older
  commits that serve as a fallback. Such a volume is now opened read-only.
- On a RAID-Z volume, an allocation could report "no space" although one free row was left.
  No data was affected.
- On a full volume, `chmod`, `chown`, setting times, changing an ACL, and replacing an
  extended attribute by one of at most the same length could fail. They now succeed.
- The check of a large volume with few files read all metadata once for every 4 GiB of the
  volume. The check now adapts to the amount of metadata: for a volume of 1 TiB with 50,000
  files, the time decreased from 36.9 s to 0.8 s.
- After a clean unmount, the check did not report that one of the two copies of the newest
  commit was missing.

### New functions

FUSE program:

- `-o compress` and `chattr +c`
- `-o subvol=NAME` and `-o subvolid=N`
- `chattr +i` and `chattr +a`
- `nxfs fsck --online`: metadata check of a mounted volume

Kernel module:

- The same options and attributes, and `fsck --online`, `snapshot`, `subvols`,
  `delete-subvol` and `send` on a mounted volume
- `fallocate`, `SEEK_DATA` and `SEEK_HOLE`, `FIEMAP`, clones (`FICLONE`), deduplication
  (`FIDEDUPERANGE`), `O_DIRECT`, `O_TMPFILE`, `fstrim`, `discard`, `norecovery`, file
  handles, NFS export, and overlayfs on NXFS

### Changed behaviour

- **The kernel module mounts a volume for reading and writing by default.** 1.0.0-alpha
  mounted it read-only. Use `-o ro` for the previous behaviour.
- Library: `MountOptions` has the new field `compress`, and `WhyReadOnly` the new value
  `GroupsUnread`; `fsck::windows` returns a `Result`; `CheckOptions::window_blocks` = 0
  selects the size of the windows automatically.

### Speed of the kernel module

Compared with 1.0.0-alpha on the same computer (median of three rounds), random overwrites
are 2.1 to 2.5 times and SQLite updates 2.1 times as fast. Creating files is 34 % slower,
writing files of 4 KiB 28 %, renaming 19 % and deleting 18 %: to prevent an overflow of the
stack, these calls now run on a separate kernel thread in nearly all cases. This will be
improved in the next version.

### Known faults

- Kernel module: when the system is very short of memory, releasing a file that was created
  with `O_TMPFILE` and later received a name can stall the volume. This is also the case in
  1.0.0-alpha. The correction is part of the next version.

Test results: [`TESTING.md`](TESTING.md) 6.

## 1.0.0-alpha (31 December 2026)

First public version.
