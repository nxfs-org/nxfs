/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/* What the static test programs vm-rw-data.c and vm-rw-mmap.c share. */
#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/mount.h>
#include <sys/swap.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#ifndef FIFREEZE
#define FIFREEZE	_IOWR('X', 119, int)
#endif
#ifndef FITHAW
#define FITHAW		_IOWR('X', 120, int)
#endif

#define __maybe_unused	__attribute__((unused))
#define PAGE	4096
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))

static void __attribute__((noreturn, format(printf, 1, 2)))
fail(const char *fmt, ...)
{
	int err = errno;
	va_list ap;

	fflush(stdout);
	printf("FAIL: ");
	va_start(ap, fmt);
	vprintf(fmt, ap);
	va_end(ap);
	printf(" (errno %d: %s)\n", err, strerror(err));
	fflush(stdout);
	exit(1);
}

#define CHECK(cond, ...) do { if (!(cond)) fail(__VA_ARGS__); } while (0)

static uint64_t rng_state = 1;

static __maybe_unused uint64_t rnd(void)
{
	rng_state ^= rng_state >> 12;
	rng_state ^= rng_state << 25;
	rng_state ^= rng_state >> 27;
	return rng_state * 0x2545f4914f6cdd1dULL;
}

static __maybe_unused uint64_t below(uint64_t n)
{
	return rnd() % n;
}

static __maybe_unused void seed_rng(uint64_t seed)
{
	rng_state = seed * 0x9e3779b97f4a7c15ULL | 1;
}

/* Byte @off of version @ver of file @key. */
static __maybe_unused uint64_t word(uint64_t key, uint64_t ver, uint64_t n)
{
	uint64_t x = key * 0x9e3779b97f4a7c15ULL ^ ver * 0xc2b2ae3d27d4eb4fULL ^
		     (n + 1) * 0x165667b19e3779f9ULL;

	x ^= x >> 29;
	x *= 0xbf58476d1ce4e5b9ULL;
	return x ^ x >> 32;
}

static __maybe_unused void pattern(unsigned char *buf, size_t len, uint64_t key, uint64_t ver,
		    uint64_t off)
{
	while (len) {
		uint64_t w = word(key, ver, off / 8);
		size_t at = off % 8, n = 8 - at < len ? 8 - at : len;

		memcpy(buf, (unsigned char *)&w + at, n);
		buf += n;
		off += n;
		len -= n;
	}
}

static __maybe_unused bool is_pattern(const unsigned char *buf, size_t len, uint64_t key,
		       uint64_t ver, uint64_t off)
{
	unsigned char want[PAGE];

	while (len) {
		size_t n = len < sizeof(want) ? len : sizeof(want);

		pattern(want, n, key, ver, off);
		if (memcmp(buf, want, n))
			return false;
		buf += n;
		off += n;
		len -= n;
	}
	return true;
}

static __maybe_unused void path_to(char *out, const char *dir, const char *fmt, ...)
{
	va_list ap;
	int n = snprintf(out, PATH_MAX, "%s/", dir);

	va_start(ap, fmt);
	vsnprintf(out + n, PATH_MAX - n, fmt, ap);
	va_end(ap);
}

static __maybe_unused void write_all(int fd, const void *buf, size_t len, off_t off,
		      const char *what)
{
	while (len) {
		ssize_t n = pwrite(fd, buf, len, off);

		CHECK(n > 0, "%s: pwrite %zu at %lld gave %zd", what, len,
		      (long long)off, n);
		buf = (const char *)buf + n;
		off += n;
		len -= n;
	}
}

static __maybe_unused size_t read_all(int fd, void *buf, size_t len, off_t off,
		       const char *what)
{
	size_t done = 0;

	while (done < len) {
		ssize_t n = pread(fd, (char *)buf + done, len - done,
				  off + done);

		CHECK(n >= 0, "%s: pread at %lld", what,
		      (long long)(off + done));
		if (!n)
			break;
		done += n;
	}
	return done;
}

static __maybe_unused int open_ok(const char *path, int flags)
{
	int fd = open(path, flags, 0644);

	CHECK(fd >= 0, "open %s", path);
	return fd;
}

static __maybe_unused off_t size_of(const char *path)
{
	struct stat st;

	CHECK(!stat(path, &st), "stat %s", path);
	return st.st_size;
}

/* Root in the VM only; harmless elsewhere. */
static __maybe_unused void drop_caches(void)
{
	int fd = open("/proc/sys/vm/drop_caches", O_WRONLY);

	if (fd < 0)
		return;
	if (write(fd, "3", 1) != 1)
		fail("drop_caches");
	close(fd);
}

static __maybe_unused void wait_children(int n, const char *what)
{
	while (n--) {
		int status;

		CHECK(wait(&status) > 0, "%s: wait", what);
		CHECK(WIFEXITED(status) && !WEXITSTATUS(status),
		      "%s: a child ended with status %#x", what, status);
	}
}

static __maybe_unused uint64_t device_sum(const char *dev)
{
	static unsigned char buf[1 << 20];
	int fd = open_ok(dev, O_RDONLY | O_DIRECT);
	void *mem = mmap(NULL, sizeof(buf), PROT_READ | PROT_WRITE,
			 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	uint64_t sum = 0;
	ssize_t n;

	CHECK(mem != MAP_FAILED, "mmap");
	while ((n = read(fd, mem, sizeof(buf))) > 0) {
		ssize_t i;

		for (i = 0; i < n; i += 8)
			sum = sum * 31 + *(uint64_t *)((char *)mem + i);
	}
	CHECK(!n, "read %s", dev);
	munmap(mem, sizeof(buf));
	close(fd);
	return sum;
}

static __maybe_unused void put_file(const char *path, const char *val)
{
	int fd = open_ok(path, O_WRONLY);

	CHECK(write(fd, val, strlen(val)) == (ssize_t)strlen(val), "%s", path);
	close(fd);
}

static __maybe_unused void set_param(const char *name, const char *val)
{
	char p[PATH_MAX];

	path_to(p, "/sys/module/nxfs/parameters", "%s", name);
	put_file(p, val);
}
