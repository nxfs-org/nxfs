/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Calls for the subvolumes of a mounted volume, on any open file or directory
 * of it. All need CAP_SYS_ADMIN. src/cli/module.rs has the same numbers and
 * structures. What is reserved is 0; a flag that is not known gives EINVAL.
 */
#ifndef NXFS_IOCTL_H
#define NXFS_IOCTL_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define NXFS_IOC_NAME_MAX	255

/* nxfs_ioc_snapshot.flags */
#define NXFS_IOC_READ_ONLY	(1U << 0)

struct nxfs_ioc_snapshot {
	__u64 id;		/* out: the number of the new subvolume */
	__u32 flags;
	__u32 name_len;
	__u8 name[256];
};

struct nxfs_ioc_delete {
	__u64 id;
	__u64 reserved;
};

/* nxfs_ioc_subvol.flags */
#define NXFS_IOC_SUBVOL_READ_ONLY	(1U << 0)
#define NXFS_IOC_SUBVOL_ENCRYPTED	(1U << 1)
#define NXFS_IOC_SUBVOL_BASIC		(1U << 2)
#define NXFS_IOC_SUBVOL_DELETING	(1U << 3)
#define NXFS_IOC_SUBVOL_DAMAGED		(1U << 4)

struct nxfs_ioc_subvol {
	__u64 id;
	__u64 parent;
	__s64 created_sec;
	__u32 created_nsec;
	__u32 flags;
	__u32 name_len;
	__u32 reserved;
	__u8 name[256];
};

struct nxfs_ioc_list {
	__u64 after;		/* only numbers above this one */
	__u64 subvols;		/* pointer to struct nxfs_ioc_subvol[count] */
	__u32 count;		/* in: room for so many; out: so many are there */
	__u32 reserved;
	__u64 default_id;	/* out */
	__u64 mounted_id;	/* out */
};

/* nxfs_ioc_send.flags */
#define NXFS_IOC_SEND_LZ4	(1U << 0)

struct nxfs_ioc_send {
	__u64 id;		/* a read-only snapshot */
	__u64 parent;		/* only the changes since this one; 0: all */
	__u32 flags;
	__u32 reserved;
};

struct nxfs_ioc_check {
	__u32 flags;		/* 0 */
	__u32 reserved;
};

/*
 * What was written before the call is in the snapshot, also from a mapping.
 * EIO: data of some file was lost since the last call. This is said once; the
 * next call makes the snapshot.
 */
#define NXFS_IOC_SNAPSHOT	_IOWR(0xe9, 1, struct nxfs_ioc_snapshot)
/* EBUSY: mounted or being sent. EINVAL: the default one. Its space comes later. */
#define NXFS_IOC_DELETE		_IOW(0xe9, 2, struct nxfs_ioc_delete)
/* In the order of the numbers. Fewer than asked for: that was the last one. */
#define NXFS_IOC_LIST		_IOWR(0xe9, 3, struct nxfs_ioc_list)

/*
 * Returns a descriptor from which the stream of docs/v1/STREAM.md is read, to
 * its end. It keeps the volume mounted and both snapshots there until it is
 * closed. A read that fails ends the stream: the kernel log says where.
 */
#define NXFS_IOC_SEND		_IOW(0xe9, 4, struct nxfs_ioc_send)

/*
 * Returns a descriptor from which the report of a check of the metadata is
 * read, as text. The reads do the work, while the volume is in use. Behind the
 * report: the end if all is in order, EUCLEAN if there are findings, ENOMEM if
 * memory was short. ENOSPC: writes needed the space that the check had kept.
 * ECANCELED: the volume has changed so that the check could not go on. The call
 * gives EBUSY if there is another check already.
 */
#define NXFS_IOC_CHECK		_IOW(0xe9, 5, struct nxfs_ioc_check)

#endif /* NXFS_IOCTL_H */
