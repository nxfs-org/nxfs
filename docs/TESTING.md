# Testing

The test suite is designed to detect data loss. Every test compares file contents and runs a complete check of the
volume; the absence of an error is not considered sufficient evidence.

## 1. Running the tests

The tests require Linux and the Rust version specified in `rust-toolchain.toml`. They need neither root privileges nor a
spare drive.

```bash
cargo test --features test-internals                     # all tests; slow without optimisation
cargo test --release --features test-internals --lib NAME # tests whose names contain NAME
cargo test --test cli                                # the command line
cargo build --lib --no-default-features --target x86_64-unknown-none
```

`test-internals` enables very small volumes and fault injection. Never use it in a build that stores real data.

`scripts/gates.sh` runs all test categories with memory and time limits. The environment
variable `GATES_DIR` sets the log directory; `SCRATCH` stands for a directory for large temporary files.

| Command | Scope |
|---|---|
| `gates.sh quick` | required before every merge: library and command line tests, short live tests of mounts and pools, and a portion of every randomised campaign that advances with each run. Excludes the long mount tests, `fsx`, `fsstress` and pjdfstest |
| `gates.sh full SCRATCH PJDFSTEST` | required before a release: all tests, with the extended matrices and all seeds |
| `gates.sh tier3 SCRATCH PJDFSTEST` | the same tests run sequentially; about five hours |
| `gates.sh quick --only REGEX`, `--plan` | run individual tests; print the plan without running it |
| `gates.sh fmt`, `nostd`, `nexos-sim`, `fuse SCRATCH` | individual stages |

The live mount tests require `/dev/fuse`, `fusermount3` and `python3`. Tests with a time
limit should be run on an otherwise idle machine.

## 2. Test categories

- **Power loss.** An in-memory device records every write and flush. The test interrupts the workload at every individual
  write, including variants in which the writes since the last flush are reordered, omitted or only partially completed.
  Each resulting image is mounted and checked, and must correspond to the state before or after the interrupted
  call. Recovery during the mount is then interrupted at each of its own writes in the same way.
- **Model comparison.** Random operations are applied to the engine and to a simple model, or to a regular
  directory (`diff-fuzz.sh`), interleaved with remounts, snapshots and simulated power loss. Any difference is a defect.
- **Corruption.** Volumes with modified fields and valid checksums are opened, read, checked, repaired
  and used. Errors are acceptable; panics, endless loops and unreported data loss are not.
- **Device and allocation failures.** The n-th read, write, flush or allocation fails, for every n.
- **Full volumes.** It must always be possible to empty them (with snapshots: after deleting the snapshots), and no commit
  may fail for lack of space. Builds with debug assertions compare the blocks of each commit with the limit from
  `v1/SPACE.md`.
- **Pools.** Members fail, return with outdated contents, and are replaced and rebuilt, with interruptions at each step.
- **Forward compatibility.** Volumes with items, trees and features that do not exist yet
  (`v1/COMPATIBILITY.md` 7) must remain intact under all operations of this version.
- **Independent reader.** `v1/model/independent` is a Python reader written from the format specification alone.
- **External test suites.** pjdfstest, and xfstests (`fsx` in every full run; the generic group as root through FUSE, and in a virtual machine on the kernel module).
- **The kernel module,** in virtual machines: `kmod/linux/test`.

Randomised tests print their seed. `NXFS_FUZZ_SEED` reproduces most of them, and `NXFS_FUZZ_ITERS`
extends them. Some categories use separate variables (`NXFS_BOOT_FUZZ_SEED`, `NXFS_FUZZ_HARNESS_SEED`,
`NXFS_RANDOM_SEED0`; `NXFS_POOL_FUZZ_ITERS`, `NXFS_WINDOW_ITERS` …); `git grep NXFS_` lists them. Seeds
that have exposed a defect are recorded in `tests/seeds.txt`.

## 3. Rules

- Every fix includes a test that fails without it. Verify this once against the previous code.
- Tests are never weakened, skipped or ignored to obtain a passing result. Tests that are `#[ignore]`d because of their
  duration are marked accordingly and are run by `full`.
- An unexplained failure blocks a release, even if a subsequent run passes.
- Test reports state what was *not* run.
- Killing a process does not simulate power loss, because the kernel retains the cached pages. Disconnecting a drive does.

## 4. Benchmarks

`scripts/perf.sh` measures common workloads through the mount. Publish the median of several rounds,
the checksum and compression settings of each filesystem, and unfavourable results as well as favourable ones.
Options that reduce data safety are never used to improve a result.

## 5. Evaluating NXFS with your own data

Real-world use is the area in which NXFS has the least coverage. The following procedure requires no spare drive and does
not put any data at risk, provided that the originals are kept.

```bash
nxfs mkfs test.img 5242880                       # 20 GiB; the file occupies only the space written
mkdir -p ~/nxfs && nxfs mount test.img ~/nxfs    # runs in the foreground

# second terminal
cp -a ~/Pictures ~/nxfs/
diff -r ~/Pictures ~/nxfs/Pictures && echo same
fusermount3 -u ~/nxfs                            # wait until the mount has exited

nxfs fsck test.img
nxfs mount test.img ~/nxfs                       # compare again, now reading from the disk
```

Then use the volume for everyday tasks: extract archives, compile software, run a database, work with `git`. Every few
days, unmount it, run `nxfs fsck`, and compare the contents with the originals.

**Power-loss test.** Use a USB drive that contains no required data, and set it up as described in [`GUIDE.md`](GUIDE.md) 2
and 3, "Physical drives". Copy files to it, record which of them were followed by `fsync` (`sync FILE`), and disconnect the
drive while copying is in progress. Then:

1. Run `sudo umount -l /mnt/photos` and wait until `nxfs mount` has exited.
2. Reconnect the drive. `nxfs fsck` must report no corruption and no leaks.
3. Everything confirmed by `fsync` must be present with the correct contents.

**Reports** should include the output of `nxfs version`, the kernel version (`uname -r`), the processor, the storage type
(image, USB, SSD …), the commands used, the output of `nxfs mount` and `nxfs fsck`, and any related lines from
`dmesg`. Do not send private files, or images that contain them.

## 6. Results for `v1.0.1-alpha`

All tests were run on x86-64 with Linux 7.0 on 1 and 2 January 2027, before the version number and the documents were
changed for the release. After that change, `gates.sh quick` passed with 2,185 jobs, and the module was built again and passed
two of its suites. The kernel module was tested in virtual machines only.

| Test | Result |
|---|---|
| `gates.sh full` | 9,615 jobs: 9,614 passed. One test exceeded the time limit of 60 minutes in one of its builds and passed when it was repeated with a longer limit |
| Long tests with random operations and simulated power loss | 8 of 8 passed |
| Kernel module | 11 suites with 292 cases, all passed: reading and writing (46), names and attributes (9), ranges of files (11), shared memory mappings (23), internal errors of the core (40), power loss (8), comparison with a model and full volumes (13), ACLs and attributes (9), damaged volumes (91), volumes that were not closed cleanly (42) |
| Kernel module on a debugging kernel | the same 11 suites with KASAN, UBSAN, kmemleak and lockdep: all passed, without any report |
| Kernel module, low memory | 10 of 10 passed |
| Kernel module, soak test | mixed load with simulated power loss at random times, and a check after each: 280 cycles, no failure. This is a few hours, not a long-term test |
| Kernel module, xfstests, generic group | 799 tests: 566 passed, 228 do not apply, 5 failed (372, 441, 500, 546, 563). The reasons are listed in [`../kmod/linux/TODO.md`](../kmod/linux/TODO.md) |
| pjdfstest, run as root through FUSE | 8,789 assertions passed, none failed. 9 further assertions are marked by the suite itself as not expected to pass on Linux |
| xfstests, generic group, run as root on a FUSE mount | 224 tests with the default options: 160 passed, 61 were skipped, 3 failed (424, 732, 798). With `-o writeback`: 161 passed, 61 skipped, 2 failed (424, 732). 424 was skipped before. It expects the attributes of `chattr` in `statx`, which Linux does not pass on for FUSE. The reasons for 732 and 798 are given in section 7 |
| Block devices, run as root | loop devices, a read-only device, and a device that returns write errors (`dm-flakey`), all passed |

*Not* repeated for this version: physical power loss and ARM under emulation (section 7). *Not* run: physical power loss of
drives connected directly by PCIe or SATA, physical ARM hardware, NFS export over a network, and use over weeks or months.

## 7. Results for `v1.0.0-alpha`

All tests were run on x86-64 with Linux 7.0 in December 2026:

| Test | Result |
|---|---|
| `gates.sh full` | 9,053 jobs, all passed. A job is one test in one build configuration, one live mount test, or one series of randomised operations |
| Library | up to 1,485 tests in each of five build configurations: debug, release, without test features, from the published package, and with parallel readers |
| Kernel module, in virtual machines | reading and writing (28), names and attributes (8), low memory (9), power loss (8), damaged volumes (91), volumes that were not closed cleanly (42), shared memory mappings (23), internal errors of the core (40), all passed. The write suites also passed on a kernel with lock checking (lockdep), slab debugging and failing allocations (`failslab`), without any report |
| Physical power loss, USB flash drive | the drive was disconnected twelve times while files were being written, replaced and deleted and snapshots were being created: four times each with the default options, `-o sync` and `-o writeback`. After each disconnection `fsck` reported no errors, and every confirmed file (1,326 at the end) and snapshot (24) was present and correct |
| Physical power loss, NVMe drive in a USB enclosure | the same test, with a second program that kept writing large files: twelve disconnections, four with each set of options. After each disconnection `fsck` reported no errors, and every confirmed file (712 at the end) and snapshot (23) was present and correct. The drive itself counted twelve unsafe shutdowns |
| pjdfstest, run as root | all 238 test files: 8,789 assertions passed, none failed. 9 further assertions are marked by the suite itself as not expected to pass on Linux |
| xfstests, generic group, run as root on a FUSE mount | 224 applicable tests with the default options: 157 passed, 64 were skipped by the suite because a feature, tool or user account is not available, 3 failed. With `-o writeback`: 158 passed, 64 skipped, 2 failed. The volumes were consistent afterwards. The failures: 631 mounts overlayfs on top of the volume, which the kernel refuses for the FUSE mount; 732 requires a second mount point, which the test setup does not permit; 798 expects written data to remain unwritten in the page cache, which the default options do not do |
| Block devices, run as root | volumes and a RAID-Z pool on loop devices, a read-only device, and a device that returns write errors (`dm-flakey`), all passed |
| ARM, emulated | library tests, and basic operation of mounted volumes and a RAID-Z pool; see [`PLATFORMS.md`](PLATFORMS.md) 3 |

*Not* run: physical power loss of drives connected directly by PCIe or SATA, physical ARM hardware, NFS export, and
tests that require root privileges on a physical drive.
