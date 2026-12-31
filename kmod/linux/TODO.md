# NXFS kernel module: open items

The module is an experimental preview for virtual machines. FUSE is the
supported interface for NXFS on Linux. The first section lists the requirements
that must be met before the module can leave preview status.

## Required before production use

| Item | Reason | Completion criteria |
|---|---|---|
| Long-term tests | The suites run for minutes. Races and leaks can take days to appear. `test/run-rw-soak.sh` runs for any time; no run of several days has been made. | Several days of mixed load with interspersed power loss; each volume passes `nxfs fsck` and matches the record of written data. |
| Debugging kernels | All write suites pass on a kernel with lockdep, `DEBUG_VM`, slab debugging and `failslab`. With KASAN, all suites pass, but only the C part is instrumented, not the Rust core. KMSAN, UBSAN and kmemleak have not been used. | All suites run on such kernels without reports. |
| xfstests | Only `fsx` is used so far. | The generic group runs; every excluded test is listed with its reason. |
| Physical devices | All tests use a virtual disk. | Power loss and disconnection tests with a USB drive, an SSD and a hard disk. |
| Review by a VFS expert | No review so far has been carried out by a kernel developer. | All findings are resolved. |

## Features

| Item | Notes |
|---|---|
| The flags "immutable" and "append only" of `chattr` | The format reserves them; the engine does not support them yet. |
| Mounting another subvolume, `subvol=` | Supported through FUSE (`-o subvol=NAME`, `-o subvolid=N`); not yet in the kernel module. |
| Pools | The module opens a single device. Pools require the member set, degraded reads, and repair. |
| Encrypted subvolumes | Require a mechanism for passing the key, and the kernel ciphers. |
| NFS export | Inode numbers are never reused, which simplifies the implementation. Requires file handles and a lookup from an inode to its parent. |
| `O_DIRECT` without a copy | Such reads and writes pass through the page cache. A read could go directly into the memory of the program where the file is not compressed. |
| A failed write of file data | It ends the mount, like a failed commit: the core has mapped the new blocks before the device has written them. Other filesystems lose only the data of that file. |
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
