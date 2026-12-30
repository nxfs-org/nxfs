/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static VM walker for NXFS targeted B-tree corruption tests.
 * Mounts an NXFS block device read-only, runs statfs, recursively walks every
 * directory/file/symlink (lstat, readdir, read, readlink), checks that every
 * error is a clean allowed errno (EUCLEAN, EIO, EINVAL, ENOENT), and unmounts.
 */
#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <unistd.h>

#ifndef EUCLEAN
#define EUCLEAN 117
#endif

#define MAX_DEPTH 64
#define MAX_ENTRIES 200000ULL
#define READ_CAP (64ULL * 1024ULL * 1024ULL)
#define MAX_BAD_LOGS 20ULL

static unsigned char read_buf[65536];
static char link_buf[4097];

struct walk_stats {
	uint64_t visited;
	uint64_t dirs;
	uint64_t files;
	uint64_t links;
	uint64_t specials;
	uint64_t errors;
	uint64_t unexpected;
	uint64_t c_euclean;
	uint64_t c_eio;
	uint64_t c_einval;
	uint64_t c_enoent;
	uint64_t bad_printed;
};

static struct walk_stats stats;

struct dir_set {
	uint8_t *used;
	uint64_t *keys;
	size_t cap;
	size_t count;
};

static struct dir_set visited_dirs;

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

static bool is_allowed_errno(int e)
{
	return e == EUCLEAN || e == EIO || e == EINVAL || e == ENOENT;
}

static void record_err(const char *op, const char *path, int e)
{
	stats.errors++;
	switch (e) {
	case EUCLEAN:
		stats.c_euclean++;
		return;
	case EIO:
		stats.c_eio++;
		return;
	case EINVAL:
		stats.c_einval++;
		return;
	case ENOENT:
		stats.c_enoent++;
		return;
	default:
		stats.unexpected++;
		if (stats.bad_printed < MAX_BAD_LOGS) {
			stats.bad_printed++;
			printf("BAD-ERRNO op=%s path=%s errno=%d name=%s\n",
			       op, path, e, errno_name(e));
		}
		return;
	}
}

static bool dir_set_grow(size_t new_cap)
{
	uint8_t *new_used = calloc(new_cap, sizeof(*new_used));
	uint64_t *new_keys = calloc(new_cap, sizeof(*new_keys));
	size_t i;

	if (!new_used || !new_keys) {
		free(new_used);
		free(new_keys);
		return false;
	}
	for (i = 0; i < visited_dirs.cap; i++) {
		if (!visited_dirs.used[i])
			continue;
		uint64_t k = visited_dirs.keys[i];
		size_t mask = new_cap - 1;
		size_t slot = (size_t)((k * 11400714819323198485ULL) >> 32) & mask;

		while (new_used[slot])
			slot = (slot + 1) & mask;
		new_used[slot] = 1;
		new_keys[slot] = k;
	}
	free(visited_dirs.used);
	free(visited_dirs.keys);
	visited_dirs.used = new_used;
	visited_dirs.keys = new_keys;
	visited_dirs.cap = new_cap;
	return true;
}

/* Returns true if newly inserted, false if already present or OOM. */
static bool dir_set_insert(uint64_t ino)
{
	size_t mask;
	size_t slot;

	if (visited_dirs.cap == 0) {
		if (!dir_set_grow(1024))
			return false;
	} else if ((visited_dirs.count + 1) * 2 >= visited_dirs.cap) {
		if (!dir_set_grow(visited_dirs.cap * 2))
			return false;
	}
	mask = visited_dirs.cap - 1;
	slot = (size_t)((ino * 11400714819323198485ULL) >> 32) & mask;
	while (visited_dirs.used[slot]) {
		if (visited_dirs.keys[slot] == ino)
			return false;
		slot = (slot + 1) & mask;
	}
	visited_dirs.used[slot] = 1;
	visited_dirs.keys[slot] = ino;
	visited_dirs.count++;
	return true;
}

static void dir_set_free(void)
{
	free(visited_dirs.used);
	free(visited_dirs.keys);
	visited_dirs.used = NULL;
	visited_dirs.keys = NULL;
	visited_dirs.cap = 0;
	visited_dirs.count = 0;
}

static void walk_file(const char *path, off_t st_size)
{
	int fd = open(path, O_RDONLY);
	uint64_t total = 0;

	if (fd < 0) {
		record_err("open", path, errno);
		return;
	}
	for (;;) {
		ssize_t n = read(fd, read_buf, sizeof(read_buf));

		if (n < 0) {
			record_err("read", path, errno);
			break;
		}
		if (n == 0)
			break;
		total += (uint64_t)n;
		if (total >= READ_CAP)
			break;
	}
	if (st_size > 0 && (uint64_t)st_size > READ_CAP) {
		off_t tail_off = st_size > 4096 ? st_size - 4096 : 0;
		ssize_t n = pread(fd, read_buf, 4096, tail_off);

		if (n < 0)
			record_err("pread", path, errno);
	}
	close(fd);
}

static void walk_path(const char *path, int depth)
{
	struct stat st;

	if (stats.visited >= MAX_ENTRIES)
		return;
	if (lstat(path, &st) != 0) {
		record_err("lstat", path, errno);
		return;
	}
	stats.visited++;

	switch (st.st_mode & S_IFMT) {
	case S_IFDIR: {
		DIR *d;
		size_t plen;

		stats.dirs++;
		if (depth >= MAX_DEPTH)
			return;
		if (!dir_set_insert((uint64_t)st.st_ino))
			return;
		d = opendir(path);
		if (!d) {
			record_err("opendir", path, errno);
			return;
		}
		plen = strlen(path);
		for (;;) {
			struct dirent *de;
			size_t nlen;
			char *child;

			errno = 0;
			de = readdir(d);
			if (!de) {
				if (errno != 0)
					record_err("readdir", path, errno);
				break;
			}
			if (strcmp(de->d_name, ".") == 0 ||
			    strcmp(de->d_name, "..") == 0)
				continue;
			if (stats.visited >= MAX_ENTRIES)
				break;
			nlen = strlen(de->d_name);
			child = malloc(plen + 1 + nlen + 1);
			if (!child)
				break;
			memcpy(child, path, plen);
			child[plen] = '/';
			memcpy(child + plen + 1, de->d_name, nlen + 1);
			walk_path(child, depth + 1);
			free(child);
		}
		closedir(d);
		break;
	}
	case S_IFREG:
		stats.files++;
		walk_file(path, st.st_size);
		break;
	case S_IFLNK: {
		ssize_t n;

		stats.links++;
		n = readlink(path, link_buf, sizeof(link_buf) - 1);
		if (n < 0)
			record_err("readlink", path, errno);
		break;
	}
	default:
		stats.specials++;
		break;
	}
}

int main(int argc, char **argv)
{
	const char *dev;
	const char *mnt;
	struct statfs sfs;
	static const fsid_t no_id;

	if (argc != 3) {
		fprintf(stderr, "usage: %s <dev> <mnt>\n", argv[0]);
		return 1;
	}
	dev = argv[1];
	mnt = argv[2];

	if (mount(dev, mnt, "nxfs", MS_RDONLY, NULL) != 0) {
		int e = errno;
		bool ok = is_allowed_errno(e);

		printf("MOUNT-FAIL errno=%d name=%s allowed=%s\n",
		       e, errno_name(e), ok ? "yes" : "no");
		if (!ok) {
			printf("BAD-ERRNO op=mount path=%s errno=%d name=%s\n",
			       dev, e, errno_name(e));
		}
		fflush(stdout);
		return ok ? 0 : 2;
	}

	printf("MOUNT-OK\n");
	fflush(stdout);

	if (statfs(mnt, &sfs) != 0)
		record_err("statfs", mnt, errno);
	else if (!memcmp(&sfs.f_fsid, &no_id, sizeof(no_id)))
		record_err("statfs shows no identity", mnt, ENODATA);

	walk_path(mnt, 0);
	dir_set_free();

	if (umount(mnt) != 0) {
		int e = errno;

		printf("UMOUNT-FAIL errno=%d name=%s\n", e, errno_name(e));
		fflush(stdout);
		return 3;
	}

	printf("UMOUNT-OK\n");
	printf("WALK-SUMMARY visited=%" PRIu64 " dirs=%" PRIu64 " files=%" PRIu64
	       " links=%" PRIu64 " specials=%" PRIu64 " errors=%" PRIu64
	       " unexpected=%" PRIu64 " euclean=%" PRIu64 " eio=%" PRIu64
	       " einval=%" PRIu64 " enoent=%" PRIu64 "\n",
	       stats.visited, stats.dirs, stats.files, stats.links,
	       stats.specials, stats.errors, stats.unexpected,
	       stats.c_euclean, stats.c_eio, stats.c_einval, stats.c_enoent);
	fflush(stdout);
	return stats.unexpected == 0 ? 0 : 2;
}
