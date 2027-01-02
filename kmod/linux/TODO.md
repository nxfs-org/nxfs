# NXFS kernel module: open items

The module is an experimental preview for virtual machines. FUSE is the
supported interface for NXFS on Linux. The first section lists the requirements
that must be met before the module can leave preview status.

## Required before production use

| Item | Reason | Completion criteria |
|---|---|---|
| Long-term tests | The suites run for minutes. Races and leaks can take days to appear. `test/run-rw-soak.sh` runs for any time; no run of several days has been made. | Several days of mixed load with interspersed power loss; each volume passes `nxfs fsck` and matches the record of written data. |
| Debugging kernels | All write suites pass on a kernel with lockdep, `DEBUG_VM`, slab debugging and `failslab`. With KASAN, which checks the C part and the Rust core, all suites pass without a report; UBSAN, kmemleak and lockdep were enabled in the same kernel. KMSAN has not been used. | All suites run on such kernels without reports. |
| xfstests | The generic group runs in a virtual machine: of 799 tests, 566 pass, 5 fail and 228 do not apply (see below). The setup is `test/run-xfstests.sh`. | It runs with every change. |
| Physical devices | All tests use a virtual disk. | Power loss and disconnection tests with a USB drive, an SSD and a hard disk. |
| Review by a VFS expert | No review so far has been carried out by a kernel developer. | All findings are resolved. |

### Failing tests of the generic group

| Test | Reason |
|---|---|
| `generic/372` | `FIEMAP` marks an extent as shared as a whole. The test clones the middle of an extent and expects separate entries for its shared and unshared parts. |
| `generic/441` | After a failed write of file data the mount is read-only, so the test cannot open its files for writing again. |
| `generic/500` | The test fills a thin device that promises more space than it has. After a failed write the mount is read-only, so the test cannot remove its file. The test leaves out Btrfs for the same reason. |
| `generic/546` | On a full volume, a clone needs space for its metadata and fails with `ENOSPC`. |
| `generic/563` | Writes to the device are not charged to the control group that has written the data. |

The tests that do not apply require features that NXFS does not have, mainly quotas,
encryption through `fscrypt`, `COLLAPSE_RANGE`, `INSERT_RANGE`, exchange
of file ranges, delayed allocation, swap files, `fsverity`, ID-mapped mounts, and other
block sizes than 4 KiB, or programs and devices that the virtual machine does not have.

## Features

| Item | Notes |
|---|---|
| Several subvolumes of one volume at the same time | A volume has one superblock, which shows one subvolume (`subvol=NAME`, `subvolid=N`). A second one needs an anonymous device number of its own, and inodes that are found by subvolume and number. |
| `receive` on a mounted volume | `receive` always requires an unmounted volume. |
| Check of names and data on a mounted volume | `fsck --online` checks the metadata only, as with FUSE. |
| Pools | The module opens a single device. Pools require the member set, degraded reads, and repair. |
| Encrypted subvolumes | Require a mechanism for passing the key, and the kernel ciphers. |
| NFS export | It has been tested with one client on the same machine (`test/run-nfs.sh`). A network, several clients and long use have not. |
| `O_DIRECT` without a copy | Such reads and writes pass through the page cache. A read could go directly into the memory of the program where the file is not compressed. |
| A failed write of file data | It ends the mount, like a failed commit: the core has mapped the new blocks before the device has written them. Other filesystems lose only the data of that file. |
| Writeback of control groups | Writes to the device are not charged to the control group that has written the data, so `io.max` and `io.weight` do not limit them exactly. |
| Names after a failed commit | Reads continue from the last commit, but names and attributes that the kernel has cached can still show the lost changes until the volume is mounted again. |

## Performance

| Item | Notes |
|---|---|
| Directory listing | Every call takes the mount-wide lock. |
| Concurrent writers | Modifications are serialised by the same lock. |
| Large uncached reads | To be measured again: read-ahead no longer blocks since `WRITE_DESIGN.md`, section 10. |

## Security

| Item | Notes |
|---|---|
| EVM labels of new files | SELinux and Smack labels are stored in the creating transaction (`security_inode_init_security()`). EVM (`evm_inode_init_security()`) is not supported yet because `inode->i_ino` and `i_generation` are assigned inside the core transaction after `security_inode_init_security()` runs. |

## Build and distribution

| Item | Notes |
|---|---|
| Other kernel versions | Only Linux 7.0 is supported. `writeback_iter()` (`WRITE_DESIGN.md`, section 4.2) and `mmap_prepare` (section 4.5) differ in other versions. |
| `RUSTC_BOOTSTRAP` | Required until the flags for return thunks and call padding are stable. |
| DKMS, packages | Users would need the Rust compiler and its source, or a prebuilt object. |
| Signed modules, Secure Boot | Not tested. |
