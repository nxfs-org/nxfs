# Benchmarks

Measured with `v1.0.0-alpha` on 28 December 2026. NXFS performs well for sequential access to large files and for
creating and renaming files. It is slower for database workloads and for the first listing of a large directory, and
through FUSE for all workloads that consist of many small operations.

## 1. Methodology

- **Two computers.** Sections 2 and 3: an older laptop (Intel Core i7-6820HK) with an NVMe drive. Section 4: a small
  server (Intel Core i5-3340S, from 2013) with an entry-level SATA SSD.
- **Virtual machines** with Linux 7.0 and 6 GiB of memory, with 4 processors on the laptop and 3 on the server. The volume
  is an 8 GiB file on the drive, opened without the host page cache.
- **Five rounds** on the laptop and three on the server, each with a new volume and in a different order. The tables
  show the median of all rounds; no values were discarded.
- **Drive state.** After several GB of writes, the NVMe drive becomes about three times slower for some time. Each run
  therefore started only once the raw drive had reached its normal speed, with a ten-second pause before each write phase.
  (An initial laptop run without this rule was discarded for all filesystems, because results for the same filesystem
  varied by up to a factor of ten.)
- **Options:** the defaults of each filesystem, `noatime`, compression disabled. The test data is random.
- **Results depend on the hardware.** Compare the columns with each other rather than with other benchmarks.

The filesystems provide different levels of data verification:

| | Checksums on data | Checksums on metadata |
|---|---|---|
| NXFS, Btrfs, ZFS, bcachefs | yes | yes |
| ext4, XFS | no | yes |
| F2FS | no | partial |
| NTFS (`ntfs-3g`) | no | no |

## 2. In the kernel, NVMe

The NXFS results are for the **preview** kernel module, which must not be used for production data. ZFS is version 2.4.1
with its default record size of 128 KiB. Higher is better, except in the last row.

| | NXFS | ext4 | XFS | Btrfs | ZFS | bcachefs | F2FS |
|---|---:|---:|---:|---:|---:|---:|---:|
| Write a large file, MiB/s | 1,060 | 1,012 | 1,074 | 655 | 1,054 | 916 | 665 |
| Read a large file, MiB/s | 1,264 | 1,293 | 1,338 | 1,249 | 1,230 | 1,048 | 1,342 |
| Write 4 KiB and `fsync`, per second | 254 | 175 | 213 | 231 | 404 | 237 | 526 |
| Create empty files, per second | 53,961 | 42,275 | 55,422 | 64,530 | 42,386 | 34,173 | 48,091 |
| Rename, per second | 51,684 | 43,371 | 77,593 | 46,062 | 41,766 | 37,763 | 39,063 |
| Delete, per second | 54,957 | 117,876 | 66,851 | 60,005 | 41,957 | 39,207 | 100,767 |
| Files of 4 KiB, with `sync` and `fsync` of the directory, per second | 18,971 | 20,148 | 13,203 | 20,931 | 19,803 | 12,597 | 23,636 |
| Random 4 KiB overwrites, sixth pass, per second | 27,431 | 82,032 | 123,493 | 38,843 | 8,134 | 14,725 | 111,646 |
| SQLite, updates per second | 15,825 | 37,203 | 34,442 | 20,302 | 23,166 | 20,200 | 34,779 |
| `ls -lR` of 10,000 files, cold cache, ms (lower is better) | 352 | 218 | 207 | 240 | 234 | 278 | 442 |

**Version 1.0.1-alpha.** A later comparison of the kernel module in both versions, in three rounds on the same laptop with
the processor at a lower clock speed, gave the following medians. Its values cannot be compared with the table above.

| NXFS kernel module, per second | 1.0.0-alpha | 1.0.1-alpha |
|---|---:|---:|
| Create empty files | 39,851 | 26,409 |
| Rename | 37,934 | 30,674 |
| Delete | 40,048 | 32,838 |
| Files of 4 KiB, with `sync` and `fsync` of the directory | 13,570 | 9,834 |
| Random 4 KiB overwrites, sixth pass | 20,281 | 42,469 |
| SQLite, updates | 11,514 | 23,783 |

To prevent an overflow of the kernel stack, calls that change names now run on a separate kernel thread in nearly all
cases, which takes additional time.

With a record size of 4 KiB, ZFS performs random overwrites much faster (79,601) but reads and writes large files
more slowly (470 and 678 MiB/s).

## 3. Through FUSE, NVMe

FUSE is the supported interface. The comparison is with `ntfs-3g` 2022.10.3, also a FUSE filesystem,
using its option `big_writes`. Both were measured together in five separate rounds. Higher is better, except in the last
row.

| | NXFS | NTFS (`ntfs-3g`) |
|---|---:|---:|
| Write a large file, MiB/s | 1,008 | 639 |
| Read a large file, MiB/s | 985 | 479 |
| Write 4 KiB and `fsync`, per second | 266 | 548 |
| Create empty files, per second | 13,886 | 12,956 |
| Rename, per second | 17,635 | 8,857 |
| Delete, per second | 25,253 | 18,582 |
| Files of 4 KiB, with `sync` and `fsync` of the directory, per second | 7,205 | 6,696 |
| Random 4 KiB overwrites, sixth pass, per second | 16,824 | 22,638 |
| SQLite, updates per second | 4,370 | 8,034 |
| `ls -lR` of 10,000 files, cold cache, ms (lower is better) | 477 | 1,128 |

NXFS is faster in seven of the ten tests, with checksums enabled for all data and metadata; `ntfs-3g` has no checksums.
NXFS is slower where small parts of a file are modified: with `fsync`, for random overwrites, and in SQLite.

## 4. A second computer: SATA SSD

For large files, almost all filesystems are limited by the drive. bcachefs and F2FS were not measured.

| | NXFS, kernel | ext4 | XFS | Btrfs | ZFS | NXFS, FUSE | `ntfs-3g`, FUSE |
|---|---:|---:|---:|---:|---:|---:|---:|
| Write a large file, MiB/s | 241 | 237 | 241 | 212 | 242 | 247 | 190 |
| Read a large file, MiB/s | 260 | 270 | 270 | 266 | 269 | 240 | 160 |
| Write 4 KiB and `fsync`, per second | 721 | 388 | 511 | 374 | 1,320 | 565 | 1,032 |
| Create empty files, per second | 35,306 | 33,840 | 33,568 | 42,943 | 25,882 | 8,991 | 9,256 |
| Rename, per second | 31,728 | 34,551 | 47,038 | 34,571 | 26,803 | 11,130 | 6,341 |
| Delete, per second | 36,637 | 76,401 | 44,240 | 38,451 | 24,746 | 14,425 | 12,688 |
| Files of 4 KiB, with `sync` and `fsync` of the directory, per second | 10,226 | 9,720 | 7,771 | 11,017 | 10,636 | 4,074 | 3,928 |
| Random 4 KiB overwrites, sixth pass, per second | 16,813 | 35,070 | 40,927 | 27,150 | 3,248 | 8,802 | 11,849 |
| SQLite, updates per second | 9,397 | 15,981 | 16,561 | 10,642 | 9,833 | 2,274 | 4,739 |
| `ls -lR` of 10,000 files, cold cache, ms (lower is better) | 621 | 289 | 282 | 330 | 337 | 746 | 1,907 |

Other services were running on this server with a low load. The results of the three rounds were consistent.

## 5. Summary

- **Both computers show the same strengths and weaknesses.**
- **Large files** are read and written at close to the speed of the drive.
- **SQLite is the weakest workload.** With the kernel module, NXFS is the slowest filesystem on both computers, although
  close to ZFS on the second, and it is considerably slower through FUSE. The first listing of a large directory is the
  second area for improvement.
- **Planned improvements** are listed in [`FEATURES.md`](FEATURES.md) 4.

## 6. Reproducing the results

`scripts/perf.sh` measures common workloads through the mount; [`TESTING.md`](TESTING.md) 4 describes the rules. Results
from other computers are welcome, including unfavourable ones.
