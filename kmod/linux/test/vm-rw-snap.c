/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Snapshots of a mounted volume while others write to it, for run-rw-data.sh.
 *
 *   load <mnt> <seconds> <names>  writers, and snapshots s<N>-<C>-<M>, of which
 *                                 the last KEEP stay; their names go to <names>
 *   check <mnt> <name>            is this snapshot, mounted at <mnt>, right?
 *   calls <mnt>                   what the calls refuse
 *   ends <mnt> <id> <size>        a stream of more than <size> bytes, and the report
 *                                 of a check, are read to the end after /tmp/go is
 *                                 there, which waits for /tmp/ready: the core has
 *                                 all of them by then
 *
 * Each writer changes one file and then a second one in the same way, one with
 * pwrite(2) and one through a mapping. A snapshot may show the first of the two
 * changes alone, never the second, and nothing older than what was there
 * before the call: C and M in its name.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/falloc.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../shim/nxfs_ioctl.h"

#define KEEP	12
#define SIZE	(1 << 20)
#define PAGE	4096

static void die(const char *what)
{
	printf("FAIL: %s: %s\n", what, strerror(errno));
	exit(1);
}

static int file(const char *name, int flags)
{
	int fd = open(name, O_RDWR | flags, 0644);

	if (fd < 0)
		die(name);
	return fd;
}

static uint64_t *mapped(const char *name, size_t size, int prot)
{
	int fd = open(name, prot & PROT_WRITE ? O_RDWR : O_RDONLY);
	void *p = fd < 0 ? MAP_FAILED :
			   mmap(NULL, size, prot, MAP_SHARED, fd, 0);

	if (p == MAP_FAILED)
		die(name);
	close(fd);
	return p;
}

/* The number is in several blocks: a write is all there or not at all. */
static void by_write(void)
{
	int a = file("a", O_CREAT), b = file("b", O_CREAT);
	static uint64_t buf[PAGE / 8];
	uint64_t n;
	size_t i;

	for (n = 1;; n++) {
		for (i = 0; i < PAGE / 8; i++)
			buf[i] = n;
		if (pwrite(a, buf, PAGE, n % 64 * PAGE) != PAGE ||
		    pwrite(a, buf, PAGE, 64 * PAGE) != PAGE ||
		    pwrite(b, buf, PAGE, 0) != PAGE)
			die("pwrite");
	}
}

static void by_mapping(void)
{
	volatile uint64_t *a = mapped("ma", PAGE, PROT_READ | PROT_WRITE);
	volatile uint64_t *b = mapped("mb", PAGE, PROT_READ | PROT_WRITE);
	uint64_t n;

	for (n = 1;; n++) {
		a[0] = n;
		__sync_synchronize();
		b[0] = n;
		__sync_synchronize();
		if (n % 64 == 0)
			usleep(50);
	}
}

/* Writes into blocks that fallocate(2) has reserved, again and again. */
static void into_reserved(void)
{
	static char buf[8 * PAGE];
	int fd = file("reserved", O_CREAT);
	unsigned int round, i;

	for (round = 1;; round++) {
		if (ftruncate(fd, 0) || fallocate(fd, 0, 0, SIZE))
			die("fallocate");
		for (i = 0; i < SIZE / sizeof(buf); i++) {
			memset(buf, 'A' + (round + i) % 26, sizeof(buf));
			if (pwrite(fd, buf, sizeof(buf), i * sizeof(buf)) !=
			    sizeof(buf))
				die("write into reserved blocks");
		}
	}
}

/* Names; some of the files are deleted while they are open. */
static void names(void)
{
	char from[32], to[32];
	unsigned int n;
	int fd;

	for (n = 0;; n++) {
		snprintf(from, sizeof(from), "names/n%u", n % 50);
		snprintf(to, sizeof(to), "names/m%u", n % 50);
		fd = file(from, O_CREAT);
		if (write(fd, from, 8) != 8 || rename(from, to))
			die("names");
		if (n % 3 == 0 && unlink(to))
			die("unlink");
		if (write(fd, to, 8) != 8 || close(fd))
			die("names, late");
	}
}

static pid_t start(void (*what)(void))
{
	pid_t pid = fork();

	if (pid < 0)
		die("fork");
	if (!pid) {
		what();
		exit(1);
	}
	return pid;
}

static int snapshot(int dir, const char *name, unsigned int flags,
		    uint64_t *id)
{
	struct nxfs_ioc_snapshot s = { .flags = flags,
				       .name_len = strlen(name) };
	int ret;

	memcpy(s.name, name, strlen(name) < 256 ? strlen(name) : 256);
	ret = ioctl(dir, NXFS_IOC_SNAPSHOT, &s);
	*id = s.id;
	return ret;
}

static int delete(int dir, uint64_t id)
{
	struct nxfs_ioc_delete d = { .id = id };

	return ioctl(dir, NXFS_IOC_DELETE, &d);
}

static double now(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec + t.tv_nsec / 1e9;
}

static void load(int seconds, const char *list)
{
	uint64_t id[KEEP] = { 0 }, c, m;
	char name[KEEP][64] = { { 0 } };
	double end = now() + seconds, begin, took, most = 0;
	volatile uint64_t *a, *b;
	unsigned int n, i;
	pid_t pid[4];
	FILE *out;
	int dir, st;

	if (mkdir("w", 0755) || chdir("w") || mkdir("names", 0755))
		die("w");
	for (i = 0; i < 4; i++) {
		static const char *const small[] = { "a", "b", "ma", "mb" };
		int fd = file(small[i], O_CREAT);

		if (ftruncate(fd, i ? PAGE : 65 * PAGE) || close(fd))
			die("ftruncate");
	}
	pid[0] = start(by_write);
	pid[1] = start(by_mapping);
	pid[2] = start(into_reserved);
	pid[3] = start(names);
	a = mapped("b", PAGE, PROT_READ);
	b = mapped("mb", PAGE, PROT_READ);
	dir = open(".", O_RDONLY);
	for (n = 0; now() < end; n++) {
		i = n % KEEP;
		if (id[i] && delete(dir, id[i]))
			die("delete a snapshot");
		c = a[0];
		m = b[0];
		snprintf(name[i], sizeof(name[i]), "s%u-%llu-%llu", n,
			 (unsigned long long)c, (unsigned long long)m);
		begin = now();
		if (snapshot(dir, name[i], n % 2 ? NXFS_IOC_READ_ONLY : 0,
			     &id[i]))
			die("snapshot");
		took = now() - begin;
		most = took > most ? took : most;
		for (i = 0; i < 4; i++)
			if (waitpid(pid[i], &st, WNOHANG))
				die("a writer has ended");
		usleep(n % 5 * 20000);
	}
	c = a[0];
	m = b[0];
	for (i = 0; i < 4; i++) {
		kill(pid[i], SIGKILL);
		waitpid(pid[i], &st, 0);
	}
	out = fopen(list, "w");
	if (!out)
		die(list);
	for (i = 0; i < KEEP; i++)
		if (id[i])
			fprintf(out, "%s\n", name[i]);
	if (fclose(out))
		die(list);
	if (n < 20 || c < 100 || m < 100)
		die("too little has happened");
	printf("SNAP-OK load: %u snapshots, %llu writes, %llu stores, at most %d ms\n",
	       n, (unsigned long long)c, (unsigned long long)m,
	       (int)(most * 1000));
}

static uint64_t block(const char *name, off_t at)
{
	static uint64_t buf[PAGE / 8];
	int fd = open(name, O_RDONLY);
	size_t i;

	if (fd < 0 || pread(fd, buf, PAGE, at) != PAGE)
		die(name);
	close(fd);
	for (i = 1; i < PAGE / 8; i++)
		if (buf[i] != buf[0]) {
			printf("FAIL: half a write in %s\n", name);
			exit(1);
		}
	return buf[0];
}

static void check(const char *name)
{
	unsigned long long n, c, m;
	uint64_t a, b, last;
	volatile uint64_t *p, *q;

	if (sscanf(name, "s%llu-%llu-%llu", &n, &c, &m) != 3 || chdir("w"))
		die(name);
	a = block("a", 64 * PAGE);
	b = block("b", 0);
	last = block("a", a % 64 * PAGE);
	p = mapped("ma", PAGE, PROT_READ);
	q = mapped("mb", PAGE, PROT_READ);
	if (b < c || a < b || a > b + 1 || (last != a) || q[0] < m ||
	    p[0] < q[0] || p[0] > q[0] + 1) {
		printf("FAIL: %s: %llu %llu %llu, mapped %llu %llu\n", name,
		       (unsigned long long)last, (unsigned long long)a,
		       (unsigned long long)b, (unsigned long long)p[0],
		       (unsigned long long)q[0]);
		exit(1);
	}
	printf("SNAP-OK check %s\n", name);
}

#define FAILS(err, call)						\
	do {								\
		errno = 0;						\
		if ((call) >= 0 || errno != (err))			\
			die("must fail with " #err ": " #call);		\
	} while (0)

static void calls(void)
{
	struct nxfs_ioc_snapshot s = { .name_len = 1, .name = "x" };
	struct nxfs_ioc_delete d = { .id = 256, .reserved = 1 };
	struct nxfs_ioc_subvol v[3];
	struct nxfs_ioc_list l = { .subvols = (uintptr_t)v, .count = 3 };
	struct nxfs_ioc_send send = {};
	int dir = open(".", O_RDONLY), stream;
	char longest[258];
	uint64_t id, other;

	if (snapshot(dir, "one", NXFS_IOC_READ_ONLY, &id) || !id)
		die("snapshot");
	FAILS(EEXIST, snapshot(dir, "one", 0, &other));
	FAILS(EINVAL, snapshot(dir, "", 0, &other));
	FAILS(EINVAL, snapshot(dir, "a/b", 0, &other));
	FAILS(EINVAL, snapshot(dir, "two", 2, &other));
	memset(longest, 'x', sizeof(longest));
	longest[256] = 0;
	FAILS(ENAMETOOLONG, snapshot(dir, longest, 0, &other));
	longest[255] = 0;
	if (snapshot(dir, longest, 0, &other) || other <= id)
		die("the longest name");
	FAILS(EFAULT, ioctl(dir, NXFS_IOC_SNAPSHOT, NULL));
	FAILS(EFAULT, ioctl(dir, NXFS_IOC_LIST, NULL));
	FAILS(EINVAL, ioctl(dir, NXFS_IOC_DELETE, &d));
	FAILS(EBUSY, delete(dir, 256));
	FAILS(ENOENT, delete(dir, 99999));
	FAILS(ENOENT, delete(dir, 0));
	if (ioctl(dir, NXFS_IOC_LIST, &l) || l.count != 3 || v[0].id != 256 ||
	    v[1].id != id || v[2].id != other || l.default_id != 256 ||
	    l.mounted_id != 256 || v[1].flags != NXFS_IOC_SUBVOL_READ_ONLY ||
	    v[2].name_len != 255 || v[1].parent != 256)
		die("the list");
	l.after = id;
	l.count = 2;
	if (ioctl(dir, NXFS_IOC_LIST, &l) || l.count != 1 || v[0].id != other)
		die("the rest of the list");
	l.after = 0;
	l.count = 1;
	l.subvols = 8;
	FAILS(EFAULT, ioctl(dir, NXFS_IOC_LIST, &l));
	send.id = id;
	stream = ioctl(dir, NXFS_IOC_SEND, &send);
	if (stream < 0 || read(stream, longest, 100) != 100)
		die("a stream");
	/* It has no position. */
	FAILS(ESPIPE, lseek(stream, 0, SEEK_SET));
	FAILS(ESPIPE, pread(stream, longest, 100, 0));
	FAILS(EBADF, write(stream, longest, 100));
	FAILS(EBUSY, delete(dir, id));
	if (close(stream))
		die("close");
	send.reserved = 1;
	FAILS(EINVAL, ioctl(dir, NXFS_IOC_SEND, &send));
	send.reserved = 0;
	if (seteuid(1000))
		die("seteuid");
	FAILS(EPERM, ioctl(dir, NXFS_IOC_SEND, &send));
	FAILS(EPERM, snapshot(dir, "user", 0, &other));
	FAILS(EPERM, delete(dir, id));
	FAILS(EPERM, ioctl(dir, NXFS_IOC_LIST, &l));
	FAILS(EPERM, ioctl(dir, NXFS_IOC_SNAPSHOT, &s));
	if (seteuid(0) || delete(dir, id))
		die("delete");
	FAILS(ENOENT, delete(dir, id));
	printf("SNAP-OK calls\n");
}

static size_t rest(int fd, const char *what)
{
	static char buf[1 << 16];
	size_t all = 0;
	ssize_t n;

	while ((n = read(fd, buf, sizeof(buf))) > 0)
		all += n;
	if (n)
		die(what);
	return all;
}

static void ends(uint64_t id, size_t size)
{
	struct nxfs_ioc_send send = { .id = id };
	struct nxfs_ioc_check check = { 0 };
	int dir = open(".", O_RDONLY | O_DIRECTORY);
	int stream = ioctl(dir, NXFS_IOC_SEND, &send);
	int report = ioctl(dir, NXFS_IOC_CHECK, &check);
	char c;

	if (dir < 0 || stream < 0 || report < 0)
		die("ends: begin");
	if (read(stream, &c, 1) != 1 || read(report, &c, 1) != 1)
		die("ends: first byte");
	close(file("/tmp/ready", O_CREAT));
	while (access("/tmp/go", F_OK))
		usleep(10000);
	if (rest(stream, "ends: stream") < size || !rest(report, "ends: report")) {
		errno = 0;
		die("ends: too short");
	}
}

int main(int argc, char **argv)
{
	setbuf(stdout, NULL);
	if (argc < 3 || chdir(argv[2]))
		return 2;
	if (!strcmp(argv[1], "load") && argc == 5)
		load(atoi(argv[3]), argv[4]);
	else if (!strcmp(argv[1], "check") && argc == 4)
		check(argv[3]);
	else if (!strcmp(argv[1], "calls"))
		calls();
	else if (!strcmp(argv[1], "ends") && argc == 5)
		ends(strtoull(argv[3], NULL, 10), strtoul(argv[4], NULL, 10));
	else
		return 2;
	return 0;
}
