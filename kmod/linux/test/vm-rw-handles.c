/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * File handles (name_to_handle_at, open_by_handle_at), for run-rw-data.sh.
 *
 *   make <mnt> <file>    make files and directories in <mnt>/h, write their
 *                        handles to <file>, and check them while the inodes
 *                        are in memory; also deleted, moved and damaged ones
 *   check <mnt> <file>   the handles lead to the same files and places again
 *   stale <mnt> <file>   none of them leads anywhere (another subvolume)
 *   race <mnt> <secs>    handles, also guessed ones, of what others make,
 *                        move and delete at the same time, while the inodes
 *                        and names leave the memory
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define COUNT	40	/* files and as many directories */
#define BYTES	MAX_HANDLE_SZ

struct handle {
	unsigned int bytes;
	int type;
	unsigned char f[BYTES];
};

struct saved {
	struct handle h;
	unsigned long long ino;
	int dir;
	char path[64];	/* below <mnt> */
};

static int mfd;

static void die(const char *what, const char *name)
{
	printf("FAIL: %s %s: %s\n", what, name, strerror(errno));
	exit(1);
}

static struct handle get(int at, const char *name, int flags)
{
	struct handle h = { .bytes = BYTES };
	int id;

	if (name_to_handle_at(at, name, (struct file_handle *)&h, &id, flags))
		die("name_to_handle_at", name);
	return h;
}

static int by_handle(const struct handle *h, int flags)
{
	struct handle copy = *h;

	return open_by_handle_at(mfd, (struct file_handle *)&copy, flags);
}

static void must_be_stale(const struct handle *h, const char *what)
{
	int fd = by_handle(h, O_RDONLY);

	if (fd >= 0) {
		errno = 0;
		die("a handle that should be stale leads to a file:", what);
	}
	if (errno != ESTALE)
		die("not ESTALE:", what);
}

static void put(const char *path, const char *text)
{
	int fd = openat(mfd, path, O_CREAT | O_WRONLY | O_TRUNC, 0644);
	size_t len = strlen(text);

	if (fd < 0 || write(fd, text, len) != (ssize_t)len || close(fd))
		die("write", path);
}

static void make_dir(const char *path)
{
	if (mkdirat(mfd, path, 0755))
		die("mkdir", path);
}

/* What the kernel calls it: known only if it found the way to the root. */
static void check_place(int fd, const char *mnt, const char *path)
{
	char link[64], is[PATH_MAX], want[PATH_MAX];
	ssize_t n;

	snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
	n = readlink(link, is, sizeof(is) - 1);
	if (n < 0)
		die("readlink", link);
	is[n] = 0;
	snprintf(want, sizeof(want), "%s/%s", mnt, path);
	if (strcmp(is, want)) {
		printf("FAIL: directory %s is at %s\n", want, is);
		exit(1);
	}
}

static void check(const struct saved *s, const char *mnt)
{
	char text[64] = "";
	struct stat st;
	int fd = by_handle(&s->h, s->dir ? O_RDONLY | O_DIRECTORY : O_RDWR);

	if (fd < 0)
		die("open_by_handle_at", s->path);
	if (fstat(fd, &st))
		die("fstat", s->path);
	if (st.st_ino != s->ino || (S_ISDIR(st.st_mode) ? 1 : 0) != s->dir) {
		printf("FAIL: %s: inode %llu instead of %llu\n", s->path,
		       (unsigned long long)st.st_ino, s->ino);
		exit(1);
	}
	if (s->dir) {
		check_place(fd, mnt, s->path);
	} else if (read(fd, text, sizeof(text) - 1) < 0 ||
		   strcmp(text, s->path)) {
		printf("FAIL: %s contains '%s'\n", s->path, text);
		exit(1);
	}
	close(fd);
}

static struct saved save(const char *path, int dir)
{
	struct saved s = { .dir = dir };
	struct stat st;

	snprintf(s.path, sizeof(s.path), "%s", path);
	if (fstatat(mfd, path, &st, AT_SYMLINK_NOFOLLOW))
		die("stat", path);
	s.ino = st.st_ino;
	s.h = get(mfd, path, 0);
	return s;
}

/* Each bit of a handle: it leads to an error or to the same file. */
static void damaged(const struct saved *s)
{
	unsigned int bit;

	for (bit = 0; bit < s->h.bytes * 8; bit++) {
		struct handle h = s->h;
		struct stat st;
		int fd;

		h.f[bit / 8] ^= 1 << bit % 8;
		fd = by_handle(&h, O_RDONLY);
		if (fd < 0) {
			if (errno != ESTALE)
				die("a damaged handle", s->path);
			continue;
		}
		if (fstat(fd, &st) || st.st_ino != s->ino) {
			printf("FAIL: bit %u of a handle leads to inode %llu\n",
			       bit, (unsigned long long)st.st_ino);
			exit(1);
		}
		close(fd);
	}
	for (bit = 0; bit < s->h.bytes; bit += 4) {
		struct handle h = s->h;

		h.bytes = bit;
		if (by_handle(&h, O_RDONLY) >= 0) {
			errno = 0;
			die("a handle that is too short", s->path);
		}
	}
}

static void deleted(void)
{
	struct handle file, dir, never;
	struct stat st;
	int fd, again;

	put("h/gone", "gone");
	make_dir("h/gonedir");
	file = get(mfd, "h/gone", 0);
	dir = get(mfd, "h/gonedir", 0);
	fd = openat(mfd, "h/gone", O_RDWR);
	if (fd < 0 || unlinkat(mfd, "h/gone", 0) ||
	    unlinkat(mfd, "h/gonedir", AT_REMOVEDIR))
		die("unlink", "h/gone");
	must_be_stale(&dir, "a directory that was removed");
	make_dir("h/opendir");
	dir = get(mfd, "h/opendir", 0);
	again = openat(mfd, "h/opendir", O_RDONLY | O_DIRECTORY);
	if (again < 0 || unlinkat(mfd, "h/opendir", AT_REMOVEDIR))
		die("rmdir", "h/opendir");
	must_be_stale(&dir, "a directory that was removed and is open");
	close(again);
	/* Open: it is still there, for a server of NFS, too. */
	again = by_handle(&file, O_RDWR);
	if (again < 0 || fstat(again, &st) || st.st_nlink)
		die("a deleted file that is open", "h/gone");
	close(fd);
	if (write(again, "more", 4) != 4)
		die("write", "h/gone");
	close(again);
	must_be_stale(&file, "a file that was deleted");
	syncfs(mfd);
	must_be_stale(&file, "a file that was deleted, after a commit");

	fd = openat(mfd, "h", O_TMPFILE | O_RDWR, 0600);
	if (fd < 0)
		die("O_TMPFILE", "h");
	never = get(fd, "", AT_EMPTY_PATH);
	again = by_handle(&never, O_RDONLY);
	if (again < 0)
		die("a file without a name", "h");
	close(again);
	close(fd);
	must_be_stale(&never, "a file that never had a name");
}

/* Makes, moves and deletes files and directories, until @end. */
static void change(int who, time_t end)
{
	char a[64], b[64], sub[80], to[80];
	unsigned int i;
	int fd;

	snprintf(a, sizeof(a), "r/a%d", who);
	snprintf(b, sizeof(b), "r/b%d", who);
	snprintf(sub, sizeof(sub), "%s/sub", a);
	snprintf(to, sizeof(to), "%s/sub", b);
	for (i = 0; time(NULL) < end; i++) {
		/* The parent of a directory changes, and the old one goes. */
		make_dir(a);
		make_dir(b);
		make_dir(sub);
		if (renameat(mfd, sub, mfd, to))
			die("rename", sub);
		if (unlinkat(mfd, a, AT_REMOVEDIR) ||
		    unlinkat(mfd, to, AT_REMOVEDIR) ||
		    unlinkat(mfd, b, AT_REMOVEDIR))
			die("rmdir", a);
		put(a, "file");
		put(b, "file");
		if (renameat(mfd, a, mfd, b) || unlinkat(mfd, b, 0))
			die("rename over", b);
		fd = openat(mfd, "r", O_TMPFILE | O_RDWR, 0600);
		if (fd < 0)
			die("O_TMPFILE", "r");
		close(fd);
	}
	printf("changed %u times\n", i);
	fflush(stdout);
}

/* Handles of the files that change() has now, and of the next numbers. */
static void follow(int who, time_t end)
{
	static const char *const names[] = { "r/a%d", "r/b%d", "r/b%d/sub" };
	struct handle last = get(mfd, "r", 0);
	unsigned int i, found = 0;

	for (i = 0; time(NULL) < end; i++) {
		struct handle h = { .bytes = BYTES };
		unsigned long long ino;
		struct stat st;
		char path[64];
		int id, fd, k;

		snprintf(path, sizeof(path), names[i % 3], who);
		if (name_to_handle_at(mfd, path, (struct file_handle *)&h, &id,
				      0)) {
			/* (b is a file and a directory in turn.) */
			if (errno != ENOENT && errno != ESTALE &&
			    errno != ENOTDIR)
				die("name_to_handle_at", path);
			h = last;
		}
		last = h;
		memcpy(&ino, h.f, sizeof(ino));
		for (k = 0; k < 40; k++) {
			fd = by_handle(&h, O_RDONLY);
			if (fd >= 0) {
				if (fstat(fd, &st) || st.st_ino != ino || k) {
					printf("FAIL: a handle of %s, number + %d, leads to %llu\n",
					       path, k,
					       (unsigned long long)st.st_ino);
					exit(1);
				}
				found++;
				close(fd);
			} else if (errno != ESTALE) {
				die(k ? "a guessed handle" : "a handle", path);
			}
			ino++;
			memcpy(h.f, &ino, sizeof(ino));
		}
	}
	printf("followed %u times, found %u\n", i, found);
	if (!found)
		exit(1);
	fflush(stdout);
}

/* Inodes and names leave the memory, so that handles have to find their way. */
static void forget(time_t end)
{
	int fd = open("/proc/sys/vm/drop_caches", O_WRONLY);

	if (fd < 0)
		die("open", "drop_caches");
	while (time(NULL) < end) {
		if (write(fd, "2", 1) != 1)
			die("write", "drop_caches");
		usleep(1000);
	}
}

static void race(int secs)
{
	time_t end = time(NULL) + secs;
	int i, status, bad = 0;

	if (mkdirat(mfd, "r", 0755) && errno != EEXIST)
		die("mkdir", "r");
	fflush(stdout);
	for (i = 0; i < 7; i++) {
		pid_t pid = fork();

		if (pid < 0)
			die("fork", "");
		if (!pid) {
			if (i == 6)
				forget(end);
			else if (i % 2)
				follow(i / 2, end);
			else
				change(i / 2, end);
			exit(0);
		}
	}
	while (wait(&status) > 0)
		bad |= status;
	if (bad)
		exit(1);
	printf("HANDLES-OK race\n");
}

int main(int argc, char **argv)
{
	static struct saved all[2 * COUNT + 1];
	char path[64], to[64];
	FILE *f;
	int i, n = 0;

	if (argc != 4)
		return 2;
	mfd = open(argv[2], O_RDONLY | O_DIRECTORY);
	if (mfd < 0)
		die("open", argv[2]);
	if (!strcmp(argv[1], "race")) {
		race(atoi(argv[3]));
		return 0;
	}
	if (!strcmp(argv[1], "make")) {
		make_dir("h");
		for (i = 0; i < COUNT; i++) {
			/* Each directory is in the one before it. */
			snprintf(path, sizeof(path), "h/d%d", i);
			make_dir(path);
			snprintf(path, sizeof(path), "h/d%d/sub", i);
			make_dir(path);
			all[n++] = save(path, 1);
			snprintf(path, sizeof(path), "h/d%d/f", i);
			put(path, path);
			all[n++] = save(path, 0);
		}
		all[n++] = save("h", 1);
		for (i = 0; i < n; i++)
			check(&all[i], argv[2]);
		damaged(&all[0]);
		damaged(&all[1]);
		deleted();
		/* A directory with another name and another parent. */
		snprintf(path, sizeof(path), "h/d%d/sub", 3);
		snprintf(to, sizeof(to), "h/d%d/sub/moved", 4);
		if (renameat(mfd, path, mfd, to))
			die("rename", path);
		snprintf(all[6].path, sizeof(all[6].path), "%s", to);
		check(&all[6], argv[2]);
		f = fopen(argv[3], "w");
		if (!f || fwrite(all, sizeof(all[0]), n, f) != (size_t)n ||
		    fclose(f))
			die("save", argv[3]);
	} else {
		f = fopen(argv[3], "r");
		n = f ? fread(all, sizeof(all[0]), 2 * COUNT + 1, f) : 0;
		if (n != 2 * COUNT + 1)
			die("read", argv[3]);
		/* The deepest first: nothing on the way is in memory. */
		for (i = n - 2; i >= 0; i--) {
			if (!strcmp(argv[1], "stale"))
				must_be_stale(&all[i].h, all[i].path);
			else
				check(&all[i], argv[2]);
		}
	}
	printf("HANDLES-OK %s %d\n", argv[1], n);
	return 0;
}
