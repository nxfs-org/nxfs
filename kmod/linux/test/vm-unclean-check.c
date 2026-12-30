/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static VM mount/statfs/umount helper for NXFS unclean / interrupted-commit
 * mount parity tests (style matches vm-walk-check.c).
 *
 * Usage:
 *   vm-unclean-check mount <dev> <mnt>
 *     Exit 0:  mounted cleanly (prints MOUNT-OK and VM-STATFS; leaves mounted)
 *     Exit 10: refused with a clean allowed errno (prints MOUNT-FAIL allowed=yes)
 *     Exit 2:  refused with an unexpected errno (prints MOUNT-FAIL allowed=no + BAD-ERRNO)
 *     Exit 3:  statfs failed after mount
 *   vm-unclean-check umount <mnt>
 *     Exit 0:  unmounted cleanly (prints UMOUNT-OK)
 *     Exit 3:  umount failed (prints UMOUNT-FAIL)
 */
#define _GNU_SOURCE

#include <errno.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/statfs.h>

#ifndef EUCLEAN
#define EUCLEAN 117
#endif

static const char *errno_name(int e)
{
	switch (e) {
	case EUCLEAN:
		return "EUCLEAN";
	case EIO:
		return "EIO";
	case EINVAL:
		return "EINVAL";
	case ENOENT:
		return "ENOENT";
	case ENOMEM:
		return "ENOMEM";
	case EFAULT:
		return "EFAULT";
	case EROFS:
		return "EROFS";
	case ENOTDIR:
		return "ENOTDIR";
	case EISDIR:
		return "EISDIR";
	case ENAMETOOLONG:
		return "ENAMETOOLONG";
	case EOVERFLOW:
		return "EOVERFLOW";
	case EOPNOTSUPP:
		return "EOPNOTSUPP";
	case ESTALE:
		return "ESTALE";
	case ELOOP:
		return "ELOOP";
	case EBUSY:
		return "EBUSY";
	case EPERM:
		return "EPERM";
	case EACCES:
		return "EACCES";
	case ENOSPC:
		return "ENOSPC";
	default:
		return "OTHER";
	}
}

static bool is_allowed_mount_errno(int e)
{
	return e == EUCLEAN || e == EIO || e == EINVAL;
}

static int do_mount(const char *dev, const char *mnt)
{
	struct statfs sfs;

	if (mount(dev, mnt, "nxfs", MS_RDONLY, NULL) != 0) {
		int e = errno;
		bool ok = is_allowed_mount_errno(e);

		printf("MOUNT-FAIL errno=%d name=%s allowed=%s\n",
		       e, errno_name(e), ok ? "yes" : "no");
		if (!ok) {
			printf("BAD-ERRNO op=mount path=%s errno=%d name=%s\n",
			       dev, e, errno_name(e));
		}
		fflush(stdout);
		return ok ? 10 : 2;
	}

	printf("MOUNT-OK\n");
	if (statfs(mnt, &sfs) != 0) {
		int e = errno;

		printf("STATFS-FAIL errno=%d name=%s\n", e, errno_name(e));
		fflush(stdout);
		(void)umount(mnt);
		return 3;
	}

	printf("VM-STATFS type=0x%llx bsize=%llu blocks=%llu bfree=%llu bavail=%llu\n",
	       (unsigned long long)sfs.f_type,
	       (unsigned long long)sfs.f_bsize,
	       (unsigned long long)sfs.f_blocks,
	       (unsigned long long)sfs.f_bfree,
	       (unsigned long long)sfs.f_bavail);
	fflush(stdout);
	return 0;
}

static int do_umount(const char *mnt)
{
	if (umount(mnt) != 0) {
		int e = errno;

		printf("UMOUNT-FAIL errno=%d name=%s\n", e, errno_name(e));
		fflush(stdout);
		return 3;
	}

	printf("UMOUNT-OK\n");
	fflush(stdout);
	return 0;
}

int main(int argc, char **argv)
{
	if (argc == 4 && strcmp(argv[1], "mount") == 0)
		return do_mount(argv[2], argv[3]);
	if (argc == 3 && strcmp(argv[1], "umount") == 0)
		return do_umount(argv[2]);

	fprintf(stderr, "usage: %s mount <dev> <mnt> | umount <mnt>\n", argv[0]);
	return 1;
}
