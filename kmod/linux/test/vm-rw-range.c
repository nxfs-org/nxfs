/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static helper for fallocate, SEEK_DATA/SEEK_HOLE, FICLONE/FICLONERANGE
 * and FIDEDUPERANGE VM tests (run-rw-range.sh). The `workload` subcommand also runs against FUSE
 * on the host (using copy_file_range so results match FUSE).
 *
 *   fallocate <dir>            default, KEEP_SIZE, PUNCH_HOLE, ZERO_RANGE
 *   seek <dir>                 SEEK_DATA / SEEK_HOLE incl. dirty & mmap pages
 *   clone <dir>                FICLONE, FICLONERANGE, copy_file_range, CoW
 *   dedupe <dir>               FIDEDUPERANGE, also beside a writer
 *   privs-limits <dir>         RLIMIT_FSIZE, SUID/SGID, security.capability
 *   mmap-race <dir> <secs>     MAP_SHARED tail-zeroing & races with range ops
 *   two-inode <dir> <secs>     bidirectional FICLONE/FICLONERANGE under lockdep
 *   full-space <dir>           full-volume space promises with range ops
 *   reserved <dir>             writes into reserved space until it ends
 *   abort-ro <dir>             read-only mount and post-abort behavior
 *   workload <dir> <seed> <n>  random ops vs memory model (FUSE parity)
 */
#include "vm-common.h"

#include <linux/falloc.h>
#include <linux/fs.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <sys/resource.h>

#ifndef FALLOC_FL_COLLAPSE_RANGE
#define FALLOC_FL_COLLAPSE_RANGE	0x08
#endif
#ifndef FALLOC_FL_INSERT_RANGE
#define FALLOC_FL_INSERT_RANGE		0x20
#endif
#ifndef FALLOC_FL_UNSHARE_RANGE
#define FALLOC_FL_UNSHARE_RANGE		0x40
#endif
#ifndef SEEK_DATA
#define SEEK_DATA	3
#endif
#ifndef SEEK_HOLE
#define SEEK_HOLE	4
#endif

#define RANGE_BIG	(20 * 1024 * 1024)	/* > 16 MiB NXFS_K_RANGE_MAX */

static __thread sigjmp_buf bus_jump;
static __thread volatile sig_atomic_t bus_armed;

static void on_bus(int sig)
{
	if (!bus_armed)
		_exit(100 + sig);
	siglongjmp(bus_jump, 1);
}

static void catch_bus(void)
{
	struct sigaction sa = { .sa_handler = on_bus, .sa_flags = SA_NODEFER };

	CHECK(!sigaction(SIGBUS, &sa, NULL), "sigaction");
}

static bool try_store(volatile unsigned char *to, const void *from, size_t len)
{
	bool ok = false;

	if (!sigsetjmp(bus_jump, 0)) {
		bus_armed = 1;
		memcpy((void *)to, from, len);
		ok = true;
	}
	bus_armed = 0;
	return ok;
}

static void check_zeros(const unsigned char *buf, size_t len, const char *what)
{
	size_t i;

	for (i = 0; i < len; i++)
		CHECK(!buf[i], "%s: byte %zu is %#x, expected 0", what, i,
		      buf[i]);
}

static void check_byte(const unsigned char *buf, size_t len, unsigned char want,
		       const char *what)
{
	size_t i;

	for (i = 0; i < len; i++)
		CHECK(buf[i] == want, "%s: byte %zu is %#x, expected %#x", what,
		      i, buf[i], want);
}

static int do_clone_range(int src, uint64_t src_off, int dst, uint64_t dst_off,
			  uint64_t len)
{
	struct file_clone_range fcr = {
		.src_fd = (int64_t)src,
		.src_offset = src_off,
		.src_length = len,
		.dest_offset = dst_off,
	};

	return ioctl(dst, FICLONERANGE, &fcr);
}

/* --- fallocate ------------------------------------------------------- */

static void test_fallocate(const char *dir)
{
	static unsigned char buf[16 * PAGE], got[16 * PAGE];
	char p[PATH_MAX];
	struct stat st;
	unsigned char *big;
	int fd, dsync_fd, dfd, i;

	pattern(buf, sizeof(buf), 1, 1, 0);

	/* Inline file -> KEEP_SIZE -> default grow. */
	path_to(p, dir, "inline");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, "hello world!", 12, 0, "inline");
	CHECK(!fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, 8 * PAGE), "KEEP_SIZE");
	CHECK(!fstat(fd, &st) && st.st_size == 12 && st.st_blocks >= 64,
	      "KEEP_SIZE stat: size=%lld blocks=%lld", (long long)st.st_size,
	      (long long)st.st_blocks);
	CHECK(!fallocate(fd, 0, 8 * PAGE, 4 * PAGE), "default grow");
	CHECK(!fstat(fd, &st) && st.st_size == 12 * PAGE, "default size");
	for (i = 0; i < 2; i++) {
		CHECK(read_all(fd, got, sizeof(got), 0, "inline") == 12 * PAGE,
		      "inline read");
		CHECK(!memcmp(got, "hello world!", 12), "inline prefix");
		check_zeros(got + 12, 12 * PAGE - 12, "inline zeros");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	close(fd);

	/* Dirty pages before PUNCH_HOLE and partial head/tail preservation. */
	path_to(p, dir, "punch");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, buf, 8 * PAGE, 0, "punch");
	CHECK(!fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
			 PAGE + 123, 4 * PAGE + 456), "punch");
	CHECK(!fstat(fd, &st) && st.st_size == 8 * PAGE, "punch size");
	for (i = 0; i < 2; i++) {
		CHECK(read_all(fd, got, 8 * PAGE, 0, "punch") == 8 * PAGE,
		      "punch read");
		CHECK(!memcmp(got, buf, PAGE + 123), "punch head");
		check_zeros(got + PAGE + 123, 4 * PAGE + 456, "punch hole");
		CHECK(!memcmp(got + 5 * PAGE + 579, buf + 5 * PAGE + 579,
			      8 * PAGE - (5 * PAGE + 579)), "punch tail");
		CHECK(lseek(fd, PAGE + 123, SEEK_HOLE) == PAGE + 123 ||
		      lseek(fd, 2 * PAGE, SEEK_HOLE) == 2 * PAGE,
		      "punch created hole");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	close(fd);

	/* ZERO_RANGE with and without KEEP_SIZE on dirty pages. */
	path_to(p, dir, "zero");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	memset(buf, 0x5c, 8 * PAGE);
	write_all(fd, buf, 8 * PAGE, 0, "zero");
	CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE,
			 PAGE + 50, 5 * PAGE + 70), "zero keep");
	CHECK(!fstat(fd, &st) && st.st_size == 8 * PAGE && st.st_blocks >= 64,
	      "zero keep stat");
	CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE, 8 * PAGE, 4 * PAGE),
	      "zero grow");
	CHECK(!fstat(fd, &st) && st.st_size == 12 * PAGE, "zero grow size");
	for (i = 0; i < 2; i++) {
		CHECK(read_all(fd, got, 12 * PAGE, 0, "zero") == 12 * PAGE,
		      "zero read");
		check_byte(got, PAGE + 50, 0x5c, "zero head");
		check_zeros(got + PAGE + 50, 5 * PAGE + 70, "zero mid");
		check_byte(got + 6 * PAGE + 120, 8 * PAGE - (6 * PAGE + 120),
			   0x5c, "zero tail");
		check_zeros(got + 8 * PAGE, 4 * PAGE, "zero ext");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	close(fd);

	/* Multi-piece (> 16 MiB) default, ZERO_RANGE, and PUNCH_HOLE. */
	big = malloc(64 * PAGE);
	CHECK(big != NULL, "malloc");
	memset(big, 0x33, 64 * PAGE);
	path_to(p, dir, "big");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(!fallocate(fd, 0, 0, RANGE_BIG), "big prealloc");
	CHECK(!fstat(fd, &st) && st.st_size == RANGE_BIG, "big size");
	write_all(fd, big, 64 * PAGE, 0, "big");
	write_all(fd, big, 64 * PAGE, RANGE_BIG - 64 * PAGE, "big end");
	CHECK(!fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
			 64 * PAGE, RANGE_BIG - 128 * PAGE), "big punch");
	CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE,
			 0, RANGE_BIG), "big zero");
	CHECK(!fsync(fd), "fsync big");
	drop_caches();
	CHECK(read_all(fd, got, 16 * PAGE, 0, "big head") == 16 * PAGE, "head");
	check_zeros(got, 16 * PAGE, "big zero head");
	CHECK(read_all(fd, got, 16 * PAGE, RANGE_BIG - 16 * PAGE, "big tail") ==
	      16 * PAGE, "tail");
	check_zeros(got, 16 * PAGE, "big zero tail");
	free(big);
	close(fd);

	/* Unsupported modes and invalid arguments. */
	path_to(p, dir, "unsup");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(fallocate(fd, FALLOC_FL_PUNCH_HOLE, 0, PAGE) < 0 &&
	      errno == EOPNOTSUPP, "punch without keep_size");
	CHECK(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE |
			FALLOC_FL_KEEP_SIZE, 0, PAGE) < 0 &&
	      errno == EOPNOTSUPP, "punch + zero");
	CHECK(fallocate(fd, FALLOC_FL_COLLAPSE_RANGE, 0, PAGE) < 0 &&
	      errno == EOPNOTSUPP, "collapse");
	CHECK(fallocate(fd, FALLOC_FL_INSERT_RANGE, 0, PAGE) < 0 &&
	      errno == EOPNOTSUPP, "insert");
	CHECK(fallocate(fd, FALLOC_FL_UNSHARE_RANGE, 0, PAGE) < 0 &&
	      errno == EOPNOTSUPP, "unshare");
	CHECK(fallocate(fd, 0, -1, PAGE) < 0 && errno == EINVAL, "neg off");
	CHECK(fallocate(fd, 0, 0, 0) < 0 && errno == EINVAL, "zero len");
	close(fd);

	dfd = open_ok(dir, O_RDONLY | O_DIRECTORY);
	CHECK(fallocate(dfd, 0, 0, PAGE) < 0 &&
	      (errno == EISDIR || errno == EBADF), "dir fallocate");
	close(dfd);

	/* O_DSYNC fallocate completes cleanly. */
	path_to(p, dir, "dsync");
	dsync_fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR | O_DSYNC);
	CHECK(!fallocate(dsync_fd, 0, 0, 4 * PAGE), "dsync fallocate");
	close(dsync_fd);

	printf("FALLOCATE-OK\n");
}

/* --- seek ------------------------------------------------------------ */

static void test_seek(const char *dir)
{
	char p[PATH_MAX];
	unsigned char *m;
	off_t cur;
	int fd, i;

	/* Empty file. */
	path_to(p, dir, "empty");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(lseek(fd, 0, SEEK_DATA) == -1 && errno == ENXIO, "empty DATA");
	CHECK(lseek(fd, 0, SEEK_HOLE) == -1 && errno == ENXIO, "empty HOLE");
	CHECK(lseek(fd, -1, SEEK_DATA) == -1 && errno == ENXIO, "neg DATA");
	CHECK(lseek(fd, -1, SEEK_HOLE) == -1 && errno == ENXIO, "neg HOLE");
	close(fd);

	/* Inline file. */
	path_to(p, dir, "inl");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, "abcde", 5, 0, "inl");
	for (i = 0; i < 2; i++) {
		CHECK(lseek(fd, 0, SEEK_DATA) == 0, "inl DATA 0");
		CHECK(lseek(fd, 2, SEEK_DATA) == 2, "inl DATA 2");
		CHECK(lseek(fd, 0, SEEK_HOLE) == 5, "inl HOLE 0");
		CHECK(lseek(fd, 5, SEEK_HOLE) == -1 && errno == ENXIO,
		      "inl HOLE EOF");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	close(fd);

	/* Sparse + preallocated + dirty write + MAP_SHARED store without fsync. */
	path_to(p, dir, "sparse");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(!fallocate(fd, 0, 0, 16 * PAGE), "prealloc");
	/* Dirty pwrite at block 2 (before fsync). */
	write_all(fd, "D", 1, 2 * PAGE, "dirty");
	/* Dirty MAP_SHARED store at block 8 (before msync/fsync). */
	m = mmap(NULL, 16 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(m != MAP_FAILED, "mmap");
	m[8 * PAGE] = 'M';
	for (i = 0; i < 2; i++) {
		CHECK(lseek(fd, 0, SEEK_HOLE) == 0, "sparse HOLE 0");
		CHECK(lseek(fd, 0, SEEK_DATA) == 2 * PAGE, "sparse DATA 0");
		CHECK(lseek(fd, 2 * PAGE, SEEK_HOLE) == 3 * PAGE,
		      "sparse HOLE 2");
		CHECK(lseek(fd, 3 * PAGE, SEEK_DATA) == 8 * PAGE,
		      "sparse DATA 3");
		CHECK(lseek(fd, 8 * PAGE, SEEK_HOLE) == 9 * PAGE,
		      "sparse HOLE 8");
		CHECK(lseek(fd, 9 * PAGE, SEEK_DATA) == -1 && errno == ENXIO,
		      "sparse DATA 9");
		/* Error leaves f_pos unchanged. */
		cur = lseek(fd, 2 * PAGE, SEEK_SET);
		CHECK(cur == 2 * PAGE, "set pos");
		CHECK(lseek(fd, 16 * PAGE, SEEK_DATA) == -1 && errno == ENXIO,
		      "EOF DATA");
		CHECK(lseek(fd, 0, SEEK_CUR) == 2 * PAGE, "pos preserved");
		if (i == 0) {
			CHECK(!msync(m, 16 * PAGE, MS_SYNC), "msync");
			CHECK(!munmap(m, 16 * PAGE), "munmap");
			drop_caches();
			m = NULL;
		}
	}
	close(fd);
	printf("SEEK-OK\n");
}

/* --- clone ----------------------------------------------------------- */

/* A pipe that holds the cached page of @fd at @off. */
static void hold_page(int fd, off_t off, int pipefd[2])
{
	loff_t at = off;

	CHECK(!pipe(pipefd), "pipe");
	CHECK(splice(fd, &at, pipefd[1], NULL, PAGE, 0) == PAGE, "splice");
}

/* A range operation replaces cached pages that somebody else holds. */
static void test_held_pages(const char *dir, const unsigned char *buf)
{
	static unsigned char got[16 * PAGE];
	char p[PATH_MAX];
	loff_t from = 0, to = 0;
	int src, dst, held[2], i;

	path_to(p, dir, "held_src");
	src = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	write_all(src, buf, 16 * PAGE, 0, "held src");
	for (i = 0; i < 4; i++) {
		path_to(p, dir, "held_dst");
		dst = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
		memset(got, 0xEE, sizeof(got));
		write_all(dst, got, 16 * PAGE, 0, "held dst");
		CHECK(!fsync(dst), "fsync held dst");
		hold_page(dst, 5 * PAGE, held);
		switch (i) {
		case 0:
			CHECK(!do_clone_range(src, 0, dst, 0, 16 * PAGE),
			      "clone over a held page");
			break;
		case 1:
			from = to = 4 * PAGE;
			CHECK(copy_file_range(src, &from, dst, &to, 4 * PAGE,
					      0) == 4 * PAGE,
			      "copy_file_range over a held page");
			break;
		case 2:
			CHECK(!fallocate(dst, FALLOC_FL_PUNCH_HOLE |
					 FALLOC_FL_KEEP_SIZE, 5 * PAGE + 9,
					 2 * PAGE), "punch a held page");
			break;
		default:
			CHECK(!fallocate(dst, FALLOC_FL_ZERO_RANGE,
					 5 * PAGE + 9, 2 * PAGE),
			      "zero a held page");
			break;
		}
		CHECK(read_all(dst, got, sizeof(got), 0, "held") == 16 * PAGE,
		      "size of held dst");
		if (i == 0) {
			CHECK(!memcmp(got, buf, 16 * PAGE), "stale after clone");
		} else if (i == 1) {
			CHECK(!memcmp(got + 4 * PAGE, buf + 4 * PAGE, 4 * PAGE),
			      "stale after copy_file_range");
			check_byte(got, 4 * PAGE, 0xEE, "before the copy");
			check_byte(got + 8 * PAGE, 8 * PAGE, 0xEE,
				   "after the copy");
		} else {
			check_zeros(got + 5 * PAGE + 9, 2 * PAGE, "held range");
			check_byte(got, 5 * PAGE + 9, 0xEE, "before the range");
			check_byte(got + 7 * PAGE + 9, 9 * PAGE - 9, 0xEE,
				   "after the range");
		}
		CHECK(!fsync(dst), "no error is left behind");
		close(held[0]);
		close(held[1]);
		close(dst);
	}
	close(src);
}

/* The largest file there can be, with little in it: a hole takes no time. */
static void test_long_holes(const char *dir)
{
	const off_t max = 0x7fffffffffffffffLL, far = 1LL << 62;
	static unsigned char buf[2 * PAGE], got[2 * PAGE];
	char ps[PATH_MAX], pd[PATH_MAX];
	time_t start = time(NULL);
	struct stat st;
	int src, dst;
	void *map;

	pattern(buf, sizeof(buf), 11, 3, 0);
	path_to(ps, dir, "long_src");
	path_to(pd, dir, "long_dst");
	src = open_ok(ps, O_CREAT | O_TRUNC | O_RDWR);
	dst = open_ok(pd, O_CREAT | O_TRUNC | O_RDWR);
	write_all(src, buf, sizeof(buf), far, "far");
	CHECK(!ftruncate(src, max), "ftruncate max");
	CHECK(!ioctl(dst, FICLONE, src), "FICLONE of a sparse file");
	CHECK(!fstat(dst, &st) && st.st_size == max, "long clone size");
	CHECK(lseek(dst, 0, SEEK_DATA) == far, "long clone: data at %lld",
	      (long long)lseek(dst, 0, SEEK_DATA));
	CHECK(pread(dst, got, sizeof(got), far) == sizeof(got) &&
	      !memcmp(got, buf, sizeof(got)), "long clone data");

	/* What is only in memory yet is in the middle of a hole on the disk. */
	map = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, dst, far / 2);
	CHECK(map != MAP_FAILED, "mmap of the hole");
	memset(map, 0x5a, PAGE);
	CHECK(!ioctl(src, FICLONE, dst), "FICLONE back");
	CHECK(pread(src, got, PAGE, far / 2) == PAGE && got[0] == 0x5a &&
	      got[PAGE - 1] == 0x5a, "a dirty page is missing in the clone");
	memset(map, 0x6b, PAGE);
	CHECK(!fallocate(dst, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0,
			 max), "punch of everything");
	CHECK(*(unsigned char *)map == 0, "a mapped page is not punched");
	munmap(map, PAGE);
	CHECK(lseek(dst, 0, SEEK_DATA) < 0 || lseek(dst, 0, SEEK_DATA) >=
	      max / PAGE * PAGE, "something is left behind a punch");
	CHECK(!fsync(dst) && !fstat(dst, &st) && st.st_blocks <= 8 &&
	      st.st_size == max, "blocks after the punch: %lld",
	      (long long)st.st_blocks);
	CHECK(time(NULL) - start < 60, "holes took %lld s",
	      (long long)(time(NULL) - start));
	close(src);
	close(dst);
	/* (Nothing can read such files to compare them.) */
	CHECK(!unlink(ps) && !unlink(pd), "unlink long files");
}

static void test_clone(const char *dir)
{
	static unsigned char buf[16 * PAGE], got[16 * PAGE];
	char ps[PATH_MAX], pd[PATH_MAX], pc[PATH_MAX];
	struct statvfs v0, v1;
	struct stat st;
	unsigned char *big, *chk;
	int src, dst, cfd, i;
	loff_t from, to;

	pattern(buf, sizeof(buf), 7, 1, 0);
	path_to(ps, dir, "src");
	path_to(pd, dir, "dst");
	src = open_ok(ps, O_CREAT | O_TRUNC | O_RDWR);
	dst = open_ok(pd, O_CREAT | O_TRUNC | O_RDWR);

	/* Dirty source cloned via FICLONE shares blocks (free space unchanged). */
	write_all(src, buf, 16 * PAGE, 0, "src");
	CHECK(!fsync(src), "fsync src");
	sync();
	CHECK(!statvfs(dir, &v0), "statvfs 0");
	CHECK(!ioctl(dst, FICLONE, src), "FICLONE");
	CHECK(!fsync(dst), "fsync dst");
	sync();
	CHECK(!statvfs(dir, &v1), "statvfs 1");
	/* Sharing avoids allocating 16 data blocks; only small metadata overhead. */
	CHECK(v1.f_bfree + 12 > v0.f_bfree, "FICLONE took %lu blocks",
	      (unsigned long)(v0.f_bfree - v1.f_bfree));
	drop_caches();
	CHECK(read_all(dst, got, sizeof(got), 0, "dst") == 16 * PAGE &&
	      !memcmp(got, buf, 16 * PAGE), "FICLONE data");

	/* Pre-populate destination cache, clone over it, verify no stale data. */
	memset(got, 0xee, 4 * PAGE);
	write_all(dst, got, 4 * PAGE, 4 * PAGE, "stale");
	CHECK(!do_clone_range(src, 0, dst, 4 * PAGE, 4 * PAGE), "FICLONERANGE");
	CHECK(read_all(dst, got, 4 * PAGE, 4 * PAGE, "after clone") == 4 * PAGE &&
	      !memcmp(got, buf, 4 * PAGE), "stale page cache after clone");
	drop_caches();
	CHECK(read_all(dst, got, 4 * PAGE, 4 * PAGE, "disk clone") == 4 * PAGE &&
	      !memcmp(got, buf, 4 * PAGE), "disk data after clone");

	/* CoW isolation: overwriting dst does not change src. */
	write_all(dst, "CHANGED", 7, 0, "cow");
	CHECK(!fsync(dst), "fsync cow");
	drop_caches();
	CHECK(read_all(src, got, 7, 0, "src intact") == 7 &&
	      !memcmp(got, buf, 7), "src mutated by dst write");

	/* Same-inode non-overlapping clone works; overlapping returns EINVAL. */
	CHECK(!do_clone_range(src, 0, src, 16 * PAGE, 4 * PAGE),
	      "same-inode non-overlap");
	CHECK(do_clone_range(src, 0, src, PAGE, 4 * PAGE) < 0 &&
	      errno == EINVAL, "same-inode overlap");

	/* copy_file_range shares/copies cleanly. */
	path_to(pc, dir, "cfr");
	cfd = open_ok(pc, O_CREAT | O_TRUNC | O_RDWR);
	from = 0;
	to = 0;
	while (from < 16 * PAGE)
		CHECK(copy_file_range(src, &from, cfd, &to, 16 * PAGE - from,
				      0) > 0, "copy_file_range");
	CHECK(!fsync(cfd), "fsync cfd");
	drop_caches();
	CHECK(read_all(cfd, got, 16 * PAGE, 0, "cfr") == 16 * PAGE &&
	      !memcmp(got, buf, 16 * PAGE), "cfr data");
	close(cfd);

	/*
	 * A hole, behind which the file has grown by pages that are not written
	 * yet: the core still has the old size.
	 */
	for (i = 0; i < 2; i++) {
		path_to(pc, dir, i ? "hole_cfr" : "hole_clone");
		cfd = open_ok(pc, O_CREAT | O_TRUNC | O_RDWR);
		write_all(cfd, buf, 8 * PAGE, 0, "before the hole");
		CHECK(!fsync(cfd), "fsync before the hole");
		write_all(cfd, buf, 100, 32 * PAGE + 5, "behind the hole");
		from = 16 * PAGE;
		to = 2 * PAGE;
		if (i)
			CHECK(copy_file_range(cfd, &from, cfd, &to, 4 * PAGE,
					      0) == 4 * PAGE,
			      "copy_file_range of a hole");
		else
			CHECK(!do_clone_range(cfd, 16 * PAGE, cfd, 2 * PAGE,
					      4 * PAGE), "clone of a hole");
		CHECK(!fsync(cfd), "fsync hole");
		drop_caches();
		CHECK(!fstat(cfd, &st) && st.st_size == 32 * PAGE + 105,
		      "size with the hole");
		CHECK(read_all(cfd, got, 8 * PAGE, 0, "hole") == 8 * PAGE &&
		      !memcmp(got, buf, 2 * PAGE) &&
		      !memcmp(got + 6 * PAGE, buf + 6 * PAGE, 2 * PAGE),
		      "data beside the cloned hole");
		check_zeros(got + 2 * PAGE, 4 * PAGE, "cloned hole");
		CHECK(read_all(cfd, got, 100, 32 * PAGE + 5, "end") == 100 &&
		      !memcmp(got, buf, 100), "data behind the hole");
		close(cfd);
	}

	close(src);
	close(dst);

	/* > 16 MiB multi-piece clone. */
	big = malloc(RANGE_BIG);
	chk = malloc(RANGE_BIG);
	CHECK(big && chk, "malloc big");
	pattern(big, RANGE_BIG, 9, 2, 0);
	path_to(ps, dir, "big_src");
	path_to(pd, dir, "big_dst");
	src = open_ok(ps, O_CREAT | O_TRUNC | O_RDWR);
	dst = open_ok(pd, O_CREAT | O_TRUNC | O_RDWR);
	for (i = 0; i < RANGE_BIG; i += 16 * PAGE)
		write_all(src, big + i, 16 * PAGE, i, "big_src");
	CHECK(!ioctl(dst, FICLONE, src), "big FICLONE");
	CHECK(!fstat(dst, &st) && st.st_size == RANGE_BIG, "big clone size");
	CHECK(!fsync(dst), "fsync big dst");
	drop_caches();
	CHECK(read_all(dst, chk, RANGE_BIG, 0, "big_dst") == RANGE_BIG &&
	      !memcmp(chk, big, RANGE_BIG), "big clone data");
	free(big);
	free(chk);
	close(src);
	close(dst);

	/* O_DSYNC clone. */
	path_to(pd, dir, "dst_dsync");
	src = open_ok(ps, O_RDONLY);
	dst = open_ok(pd, O_CREAT | O_TRUNC | O_RDWR | O_DSYNC);
	CHECK(!do_clone_range(src, 0, dst, 0, 4 * PAGE), "O_DSYNC clone");
	close(src);
	close(dst);

	test_held_pages(dir, buf);
	test_long_holes(dir);
	printf("CLONE-OK\n");
}

/*
 * The answer of FIDEDUPERANGE for one range; *done: how many bytes. (That is the length
 * asked for, also if a part of a block at the end was left out: the VFS says so.)
 */
static int do_dedupe(int src, off_t from, int dst, off_t to, uint64_t len,
		     uint64_t *done)
{
	struct {
		struct file_dedupe_range range;
		struct file_dedupe_range_info info;
	} arg;

	memset(&arg, 0, sizeof(arg));
	arg.range.src_offset = from;
	arg.range.src_length = len;
	arg.range.dest_count = 1;
	arg.range.info[0].dest_fd = dst;
	arg.range.info[0].dest_offset = to;
	if (ioctl(src, FIDEDUPERANGE, &arg))
		return -errno;
	*done = arg.range.info[0].bytes_deduped;
	return arg.range.info[0].status;
}

struct dedupe_race {
	int src, dst;
	volatile int stop;
	unsigned long same, differs;
};

static void *dedupe_loop(void *arg)
{
	struct dedupe_race *r = arg;
	uint64_t done;

	while (!r->stop) {
		int ret = do_dedupe(r->src, 0, r->dst, 0, 16 * PAGE, &done);

		if (ret == FILE_DEDUPE_RANGE_SAME)
			r->same++;
		else if (ret == FILE_DEDUPE_RANGE_DIFFERS)
			r->differs++;
		else
			CHECK(0, "dedupe beside a writer: %d", ret);
	}
	return NULL;
}

static void test_dedupe(const char *dir)
{
	static unsigned char buf[16 * PAGE], got[16 * PAGE];
	char ps[PATH_MAX], pd[PATH_MAX];
	struct dedupe_race race = { 0 };
	struct rlimit limit, small;
	struct statvfs v0, v1;
	struct stat before, after;
	unsigned char *map, *big;
	pthread_t thread;
	uint64_t done;
	int src, dst, ret, i, n;

	pattern(buf, sizeof(buf), 21, 4, 0);
	path_to(ps, dir, "dedupe_src");
	path_to(pd, dir, "dedupe_dst");
	src = open_ok(ps, O_CREAT | O_TRUNC | O_RDWR);
	dst = open_ok(pd, O_CREAT | O_TRUNC | O_RDWR);
	write_all(src, buf, 16 * PAGE, 0, "src");
	write_all(dst, buf, 16 * PAGE, 0, "dst");
	CHECK(!fchmod(dst, 06755), "chmod");
	CHECK(!fsync(src) && !fsync(dst), "fsync");
	sync();
	CHECK(!statvfs(dir, &v0) && !fstat(dst, &before), "stat before");
	usleep(20000);
	ret = do_dedupe(src, 0, dst, 0, 16 * PAGE, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME && done == 16 * PAGE,
	      "dedupe: %d, %llu bytes", ret, (unsigned long long)done);
	CHECK(!fsync(dst), "fsync dst");
	sync();
	CHECK(!statvfs(dir, &v1) && !fstat(dst, &after), "stat after");
	CHECK(v1.f_bfree >= v0.f_bfree + 8, "dedupe gave back %ld blocks",
	      (long)(v1.f_bfree - v0.f_bfree));
	CHECK(before.st_mtim.tv_sec == after.st_mtim.tv_sec &&
	      before.st_mtim.tv_nsec == after.st_mtim.tv_nsec &&
	      before.st_ctim.tv_sec == after.st_ctim.tv_sec &&
	      before.st_ctim.tv_nsec == after.st_ctim.tv_nsec &&
	      before.st_mode == after.st_mode &&
	      before.st_size == after.st_size &&
	      before.st_blocks == after.st_blocks, "dedupe changed the inode");
	drop_caches();
	CHECK(read_all(dst, got, sizeof(got), 0, "dst") == 16 * PAGE &&
	      !memcmp(got, buf, sizeof(got)), "data after dedupe");
	/* Once more: nothing is left to do. */
	ret = do_dedupe(src, 0, dst, 0, 16 * PAGE, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME && done == 16 * PAGE,
	      "dedupe again: %d, %llu bytes", ret, (unsigned long long)done);
	/* They are two files still. */
	write_all(dst, "CHANGED", 7, 3 * PAGE, "cow");
	drop_caches();
	CHECK(read_all(src, got, sizeof(got), 0, "src") == 16 * PAGE &&
	      !memcmp(got, buf, sizeof(got)), "a write went to both files");

	/* Different data, on the disk or only in a mapping. */
	ret = do_dedupe(src, 0, dst, 0, 16 * PAGE, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_DIFFERS && !done,
	      "dedupe of different data: %d, %llu bytes", ret,
	      (unsigned long long)done);
	write_all(dst, buf + 3 * PAGE, 7, 3 * PAGE, "back");
	map = mmap(NULL, 16 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, dst, 0);
	CHECK(map != MAP_FAILED, "mmap");
	map[9 * PAGE + 5] ^= 1;
	ret = do_dedupe(src, 0, dst, 0, 16 * PAGE, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_DIFFERS, "dirty page: %d", ret);
	map[9 * PAGE + 5] ^= 1;
	ret = do_dedupe(src, 0, dst, 0, 16 * PAGE, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME, "dirty page, same: %d", ret);

	/* What a store changes meanwhile is not lost. */
	race.src = src;
	race.dst = dst;
	CHECK(!pthread_create(&thread, NULL, dedupe_loop, &race), "thread");
	for (n = 0; n < 4000; n++) {
		i = (n % 16) * PAGE + 11;
		map[i] = ~buf[i];
		if (n % 3)
			sched_yield();
		CHECK(map[i] == (unsigned char)~buf[i], "a store got lost");
		if (n < 4000 - 16)
			map[i] = buf[i];
		if (n % 64 == 63)
			usleep(500);
	}
	race.stop = 1;
	CHECK(!pthread_join(thread, NULL), "join");
	printf("dedupe beside a writer: %lu same, %lu different\n", race.same,
	       race.differs);
	munmap(map, 16 * PAGE);
	CHECK(!fsync(dst), "fsync after the race");
	drop_caches();
	CHECK(read_all(dst, got, sizeof(got), 0, "race") == 16 * PAGE, "read");
	for (i = 0; i < 16 * PAGE; i++)
		CHECK(got[i] == (unsigned char)(i % PAGE == 11 ? ~buf[i] :
						buf[i]),
		      "byte %d is wrong after the race", i);

	/* Ends inside a block: shared if both files end there, else without it. */
	CHECK(!ftruncate(src, 0) && !ftruncate(dst, 0), "truncate");
	write_all(src, buf, 4 * PAGE + 100, 0, "src tail");
	write_all(dst, buf, 4 * PAGE + 100, 0, "dst tail");
	ret = do_dedupe(src, 0, dst, 0, 4 * PAGE + 100, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME && done == 4 * PAGE + 100,
	      "both ends: %d, %llu bytes", ret, (unsigned long long)done);
	write_all(dst, buf, 100, 4 * PAGE + 100, "dst longer");
	ret = do_dedupe(src, 0, dst, 0, 4 * PAGE + 100, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME && done == 4 * PAGE + 100,
	      "one end: %d, %llu bytes", ret, (unsigned long long)done);
	drop_caches();
	CHECK(read_all(dst, got, 4 * PAGE + 200, 0, "tails") == 4 * PAGE + 200 &&
	      !memcmp(got, buf, 4 * PAGE + 100) &&
	      !memcmp(got + 4 * PAGE + 100, buf, 100), "data of the tails");

	/* A hole for zeros, and a range that is no good. */
	CHECK(!ftruncate(src, 0) && !ftruncate(dst, 0), "truncate 2");
	CHECK(!ftruncate(src, 8 * PAGE), "a hole");
	memset(got, 0, sizeof(got));
	write_all(dst, got, 8 * PAGE, 0, "zeros");
	ret = do_dedupe(src, 0, dst, 0, 8 * PAGE, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME && done == 8 * PAGE,
	      "zeros: %d, %llu bytes", ret, (unsigned long long)done);
	CHECK(!fsync(dst) && !fstat(dst, &after) && after.st_blocks <= 1,
	      "zeros still have %lld sectors", (long long)after.st_blocks);
	CHECK(do_dedupe(src, 0, dst, 0, 9 * PAGE, &done) == -EINVAL,
	      "behind the end");
	CHECK(do_dedupe(src, 1, dst, 0, PAGE, &done) == -EINVAL, "unaligned");
	CHECK(do_dedupe(src, 0, src, PAGE, 2 * PAGE, &done) == -EINVAL,
	      "overlap");

	/* A long range: several pieces. */
	big = malloc(RANGE_BIG);
	CHECK(big, "malloc");
	pattern(big, RANGE_BIG, 5, 6, 0);
	for (i = 0; i < RANGE_BIG; i += 16 * PAGE) {
		write_all(src, big + i, 16 * PAGE, i, "big src");
		write_all(dst, big + i, 16 * PAGE, i, "big dst");
	}
	CHECK(!fsync(src) && !fsync(dst), "fsync big");
	sync();
	CHECK(!statvfs(dir, &v0), "statvfs big");
	/* All of it, or it says that it differs, also far behind the first piece. */
	big[RANGE_BIG - 5] ^= 1;
	write_all(dst, big + RANGE_BIG - 5, 1, RANGE_BIG - 5, "one byte");
	ret = do_dedupe(src, 0, dst, 0, RANGE_BIG, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_DIFFERS && !done, "big, differs: %d", ret);
	big[RANGE_BIG - 5] ^= 1;
	write_all(dst, big + RANGE_BIG - 5, 1, RANGE_BIG - 5, "back");
	ret = do_dedupe(src, 0, dst, 0, RANGE_BIG, &done);
	CHECK(ret == FILE_DEDUPE_RANGE_SAME && done == RANGE_BIG,
	      "big: %d, %llu bytes", ret, (unsigned long long)done);
	CHECK(!fsync(dst), "fsync big dst");
	sync();
	CHECK(!statvfs(dir, &v1), "statvfs big 2");
	CHECK(v1.f_bfree >= v0.f_bfree + RANGE_BIG / PAGE - 200,
	      "big gave back %ld blocks", (long)(v1.f_bfree - v0.f_bfree));
	CHECK(do_dedupe(src, 0, dst, PAGE, RANGE_BIG, &done) == -EINVAL,
	      "big, behind the end");
	CHECK(do_dedupe(src, 0, src, 9 << 20, 10 << 20, &done) == -EINVAL,
	      "big overlap");
	/* A limit for the size inside a block: no answer for what is behind it. */
	signal(SIGXFSZ, SIG_IGN);
	CHECK(!getrlimit(RLIMIT_FSIZE, &limit), "getrlimit");
	small = limit;
	small.rlim_cur = (16 << 20) + 100;
	write_all(dst, "x", 1, RANGE_BIG - 5, "differs behind the limit");
	CHECK(!setrlimit(RLIMIT_FSIZE, &small), "setrlimit");
	ret = do_dedupe(src, 0, dst, 0, RANGE_BIG, &done);
	CHECK(!setrlimit(RLIMIT_FSIZE, &limit), "setrlimit back");
	CHECK(ret == -EFBIG, "behind RLIMIT_FSIZE: %d", ret);
	write_all(dst, big + RANGE_BIG - 5, 1, RANGE_BIG - 5, "back 2");
	drop_caches();
	for (i = 0; i < RANGE_BIG; i += 16 * PAGE)
		CHECK(read_all(dst, got, 16 * PAGE, i, "big") == 16 * PAGE &&
		      !memcmp(got, big + i, 16 * PAGE), "big data at %d", i);
	free(big);
	close(src);
	close(dst);
	printf("DEDUPE-OK\n");
}

/* --- privs-limits ---------------------------------------------------- */

static void set_cap_xattr(const char *path)
{
	/* Little-endian Linux v2 file capability: magic 0x02000001, perm=1. */
	unsigned char cap[20] = {
		0x01, 0x00, 0x00, 0x02,
		0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
		0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
	};

	CHECK(!setxattr(path, "security.capability", cap, sizeof(cap), 0),
	      "setxattr security.capability");
}

static void check_no_cap(const char *path, const char *what)
{
	unsigned char tmp[64];

	CHECK(getxattr(path, "security.capability", tmp, sizeof(tmp)) < 0 &&
	      errno == ENODATA, "%s kept security.capability", what);
}

static void run_as_user_op(const char *src, const char *dst, int op)
{
	pid_t pid = fork();

	CHECK(pid >= 0, "fork");
	if (!pid) {
		int fd, sfd;

		CHECK(!setgid(1000) && !setuid(1000), "setuid");
		fd = open_ok(dst, O_RDWR);
		switch (op) {
		case 0:
			CHECK(!fallocate(fd, 0, 0, 2 * PAGE), "user falloc");
			break;
		case 1:
			CHECK(!fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, 2 * PAGE),
			      "user keep_size");
			break;
		case 2:
			CHECK(!fallocate(fd, FALLOC_FL_PUNCH_HOLE |
					 FALLOC_FL_KEEP_SIZE, 0, PAGE),
			      "user punch");
			break;
		case 3:
			CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE |
					 FALLOC_FL_KEEP_SIZE, 0, PAGE),
			      "user zero");
			break;
		case 4:
			sfd = open_ok(src, O_RDONLY);
			CHECK(!do_clone_range(sfd, 0, fd, 0, PAGE),
			      "user clone");
			close(sfd);
			break;
		}
		close(fd);
		_exit(0);
	}
	wait_children(1, "run_as_user_op");
}

static void test_privs_limits(const char *dir)
{
	static const char *const names[] = {
		"falloc", "keep", "punch", "zero", "clone"
	};
	char ps[PATH_MAX], pd[PATH_MAX];
	struct stat st;
	int fd, op;
	pid_t pid;

	path_to(ps, dir, "psrc");
	path_to(pd, dir, "pdst");
	fd = open_ok(ps, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, "ABCD", 4, 0, "psrc");
	CHECK(!ftruncate(fd, 4 * PAGE), "ftruncate");
	close(fd);

	fd = open_ok(pd, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(!ftruncate(fd, 4 * PAGE), "ftruncate");
	CHECK(!fchown(fd, 1000, 1000), "fchown");
	close(fd);

	for (op = 0; op < 5; op++) {
		CHECK(!chmod(pd, 06777), "chmod");
		set_cap_xattr(pd);
		run_as_user_op(ps, pd, op);
		CHECK(!stat(pd, &st) && (st.st_mode & 07777) == 0777,
		      "%s kept set-id bits: %o", names[op], st.st_mode);
		check_no_cap(pd, names[op]);
	}

	/* Root keeps set-id bits on fallocate / clone. */
	CHECK(!chmod(pd, 06777), "chmod");
	fd = open_ok(pd, O_RDWR);
	CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 0,
			 PAGE), "root zero");
	CHECK(!fstat(fd, &st) && (st.st_mode & 07777) == 06777,
	      "root lost set-id bits: %o", st.st_mode);
	close(fd);

	/* RLIMIT_FSIZE enforced on growing fallocate and clone; KEEP_SIZE ok. */
	pid = fork();
	CHECK(pid >= 0, "fork");
	if (!pid) {
		struct rlimit rl = { 2 * PAGE, 2 * PAGE };
		int sfd = open_ok(ps, O_RDONLY);
		int dfd = open_ok(pd, O_RDWR);

		signal(SIGXFSZ, SIG_IGN);
		CHECK(!setrlimit(RLIMIT_FSIZE, &rl), "setrlimit");
		CHECK(!ftruncate(dfd, PAGE), "truncate");
		CHECK(fallocate(dfd, 0, 0, 4 * PAGE) < 0 && errno == EFBIG,
		      "RLIMIT_FSIZE default fallocate");
		CHECK(!fallocate(dfd, FALLOC_FL_KEEP_SIZE, 0, 4 * PAGE),
		      "RLIMIT_FSIZE KEEP_SIZE");
		CHECK(do_clone_range(sfd, 0, dfd, 2 * PAGE, 2 * PAGE) < 0 &&
		      errno == EFBIG, "RLIMIT_FSIZE clone");
		close(sfd);
		close(dfd);
		_exit(0);
	}
	wait_children(1, "rlimit");
	printf("PRIVS-LIMITS-OK\n");
}

/* --- mmap-race ------------------------------------------------------- */

static void test_mmap_race(const char *dir, int secs)
{
	enum { LEN = 16 * PAGE };
	static unsigned char pat[LEN], got[LEN];
	char p[PATH_MAX], q[PATH_MAX];
	unsigned char *m;
	volatile int *stop;
	time_t end;
	int fd, src, i;

	catch_bus();
	pattern(pat, LEN, 5, 5, 0);

	/* Tail zeroing on fallocate growth past partial last page. */
	path_to(p, dir, "tail");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, pat, 100, 0, "tail");
	m = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(m != MAP_FAILED, "mmap");
	memset(m + 100, 0xaa, PAGE - 100);
	CHECK(!fallocate(fd, 0, PAGE, 2 * PAGE), "fallocate grow");
	CHECK(read_all(fd, got, 3 * PAGE, 0, "tail") == 3 * PAGE, "tail read");
	CHECK(!memcmp(got, pat, 100), "tail prefix");
	check_zeros(got + 100, 3 * PAGE - 100, "tail zeroed");
	munmap(m, 4 * PAGE);
	close(fd);

	/* Concurrent MAP_SHARED stores vs PUNCH_HOLE, ZERO_RANGE, SEEK, CLONE. */
	stop = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
		    MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	CHECK(stop != MAP_FAILED, "mmap stop");
	path_to(p, dir, "race");
	path_to(q, dir, "src");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	src = open_ok(q, O_CREAT | O_TRUNC | O_RDWR);
	write_all(src, pat, LEN, 0, "src");
	CHECK(!ftruncate(fd, LEN), "ftruncate");
	for (i = 0; i < 2; i++) {
		if (!fork()) {
			unsigned char *rm = mmap(NULL, LEN,
						 PROT_READ | PROT_WRITE,
						 MAP_SHARED, fd, 0);
			uint64_t pg = 0;

			CHECK(rm != MAP_FAILED, "mmap");
			catch_bus();
			while (!*stop) {
				try_store(rm + (pg % 16) * PAGE,
					  pat + (pg % 16) * PAGE, 64);
				pg++;
			}
			_exit(0);
		}
	}
	end = time(NULL) + secs;
	seed_rng(77);
	while (time(NULL) < end) {
		off_t off = (off_t)below(15) * PAGE;
		off_t len = (off_t)(1 + below(4)) * PAGE;

		if (off + len > LEN)
			len = LEN - off;
		switch (below(4)) {
		case 0:
			CHECK(!fallocate(fd, FALLOC_FL_PUNCH_HOLE |
					 FALLOC_FL_KEEP_SIZE, off, len),
			      "race punch");
			break;
		case 1:
			CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE |
					 FALLOC_FL_KEEP_SIZE, off, len),
			      "race zero");
			break;
		case 2:
			(void)lseek(fd, off, SEEK_DATA);
			(void)lseek(fd, off, SEEK_HOLE);
			break;
		case 3:
			CHECK(!do_clone_range(src, off, fd, off, len),
			      "race clone");
			break;
		}
	}
	*stop = 1;
	wait_children(2, "mmap-race");
	CHECK(!fsync(fd), "fsync");
	close(src);
	close(fd);
	printf("MMAP-RACE-OK\n");
}

/* --- two-inode ------------------------------------------------------- */

static void test_two_inode(const char *dir, int secs)
{
	enum { LEN = 8 * PAGE };
	static unsigned char buf[LEN];
	char pa[PATH_MAX], pb[PATH_MAX];
	volatile int *stop;
	int fa, fb, i;
	time_t end;

	stop = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
		    MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	CHECK(stop != MAP_FAILED, "mmap stop");
	path_to(pa, dir, "a");
	path_to(pb, dir, "b");
	fa = open_ok(pa, O_CREAT | O_TRUNC | O_RDWR);
	fb = open_ok(pb, O_CREAT | O_TRUNC | O_RDWR);
	memset(buf, 0x41, LEN);
	write_all(fa, buf, LEN, 0, "a");
	memset(buf, 0x42, LEN);
	write_all(fb, buf, LEN, 0, "b");
	close(fa);
	close(fb);

	for (i = 0; i < 4; i++) {
		if (!fork()) {
			int a = open_ok(i % 2 ? pb : pa, O_RDWR);
			int b = open_ok(i % 2 ? pa : pb, O_RDWR);

			seed_rng(200 + i);
			while (!*stop) {
				off_t off = (off_t)below(7) * PAGE;

				if (i < 2)
					CHECK(!do_clone_range(a, off, b, off,
							      PAGE),
					      "bidir clone");
				else if (below(2))
					write_all(a, buf, PAGE, off, "w");
				else
					CHECK(!fallocate(a,
							 FALLOC_FL_PUNCH_HOLE |
							 FALLOC_FL_KEEP_SIZE,
							 off, PAGE), "p");
			}
			close(a);
			close(b);
			_exit(0);
		}
	}
	end = time(NULL) + secs;
	while (time(NULL) < end)
		usleep(50000);
	*stop = 1;
	wait_children(4, "two-inode");
	printf("TWO-INODE-OK\n");
}

/* --- full-space ------------------------------------------------------ */

static void test_full_space(const char *dir)
{
	static unsigned char buf[64 * PAGE], got[64 * PAGE];
	char p[PATH_MAX], q[PATH_MAX];
	int fd, pre, small, i, enospc = 0;

	pattern(buf, sizeof(buf), 5, 3, 0);
	path_to(p, dir, "pre");
	pre = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(!fallocate(pre, 0, 0, 64 * PAGE), "reserve pre");
	CHECK(!fsync(pre), "fsync pre");

	path_to(q, dir, "small");
	small = open_ok(q, O_CREAT | O_TRUNC | O_RDWR);
	path_to(q, dir, "filler");
	fd = open_ok(q, O_CREAT | O_TRUNC | O_RDWR);
	for (i = 0; i < 2500; i++) {
		int rc = fallocate(fd, 0, (off_t)i * 8 * PAGE, 8 * PAGE);

		if (rc) {
			CHECK(errno == ENOSPC, "fill fallocate");
			enospc++;
			break;
		}
	}
	CHECK(enospc > 0, "volume never filled");
	/* Take what is left for data, too. */
	for (i = 0; pwrite(small, buf, PAGE, (off_t)i * 2 * PAGE) == PAGE; i++)
		CHECK(i < 20000, "volume never full");
	CHECK(errno == ENOSPC, "fill write");
	/*
	 * Writing into previously preallocated space succeeds when full: many
	 * pages at once, single ones in any order, and a part of a page.
	 */
	write_all(pre, buf, 8 * PAGE, 0, "write preallocated");
	for (i = 0; i < 48; i++) {
		int at = 8 + i * 29 % 48;

		write_all(pre, buf + at * PAGE, PAGE, (off_t)at * PAGE,
			  "write a preallocated page");
	}
	write_all(pre, buf + 60 * PAGE + 7, 100, 60 * PAGE + 7,
		  "write a part of a preallocated page");
	CHECK(!fsync(pre), "fsync pre on full volume");
	drop_caches();
	CHECK(read_all(pre, got, sizeof(got), 0, "pre") == 64 * PAGE &&
	      !memcmp(got, buf, 56 * PAGE) &&
	      !memcmp(got + 60 * PAGE + 7, buf + 60 * PAGE + 7, 100),
	      "data in preallocated space");
	check_zeros(got + 56 * PAGE, 4 * PAGE + 7, "unwritten part");
	check_zeros(got + 60 * PAGE + 107, 4 * PAGE - 107, "unwritten part");
	close(small);
	/* Punching frees space even when full. */
	CHECK(!fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
			 0, 32 * PAGE), "punch on full volume");
	CHECK(!fsync(fd), "fsync after punch");
	close(pre);
	close(fd);
	printf("FULL-SPACE-OK\n");
}

/* --- reserved -------------------------------------------------------- */

#define RESERVED	9000

/*
 * Single pages of a large reservation on a full volume, until the reserve for
 * tree nodes is used up. A page that write() has accepted is there, whoever else
 * calls fsync(); one that it has refused leaves nothing behind. Some of the writes
 * are of two pages, with O_DIRECT: the first can be accepted without the second.
 */
static void test_reserved(const char *dir)
{
	static unsigned char buf[8 * PAGE], got[PAGE], state[RESERVED];
	char p[PATH_MAX], q[PATH_MAX];
	int fd, dfd, fill, i, k, at = 0, accepted = 0, refused = 0, part = 0;
	loff_t from = 0, to = 0;
	volatile int *stop;
	struct stat st;
	pid_t child;

	stop = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
		    MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	CHECK(stop != MAP_FAILED, "mmap stop");
	path_to(p, dir, "reserved");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(!fallocate(fd, 0, 0, (off_t)RESERVED * PAGE), "reserve");
	CHECK(!fallocate(fd, FALLOC_FL_KEEP_SIZE, (off_t)RESERVED * PAGE,
			 64 * PAGE), "reserve behind the end");
	dfd = open_ok(p, O_RDWR | O_DIRECT);
	path_to(q, dir, "filler");
	fill = open_ok(q, O_CREAT | O_TRUNC | O_RDWR);
	for (i = 0; !fallocate(fill, 0, (off_t)i * 8 * PAGE, 8 * PAGE); i++)
		;
	CHECK(errno == ENOSPC, "fill fallocate");
	memset(buf, 0x11, sizeof(buf));
	for (i = 0; pwrite(fill, buf, PAGE, (off_t)(1 << 20) * PAGE +
			   (off_t)i * 2 * PAGE) == PAGE; i++)
		;
	CHECK(errno == ENOSPC, "fill write");
	CHECK(!fsync(fill), "fsync filler");

	child = fork();
	if (!child) {
		int other = open_ok(p, O_RDWR);

		while (!*stop)
			fsync(other);
		_exit(0);
	}
	CHECK(child > 0, "fork");
	for (i = 0; i < RESERVED / 2; i++) {
		int pages = i % 2 ? 2 : 1;
		ssize_t n;

		/* (Every even page once: 3571 is a prime.) */
		at = (int)((long)i * 3571 % (RESERVED / 2)) * 2;
		for (k = 0; k < pages; k++)
			memset(buf + k * PAGE, 1 + (at + k) % 251, PAGE);
		n = pwrite(pages == 2 ? dfd : fd, buf, pages * PAGE,
			   (off_t)at * PAGE);
		CHECK((n > 0 && n <= pages * PAGE && n % PAGE == 0) ||
		      (n < 0 && errno == ENOSPC), "write %d", at);
		for (k = 0; k < pages; k++) {
			state[at + k] = n >= (k + 1) * PAGE ? 1 : 2;
			accepted += state[at + k] == 1;
			refused += state[at + k] == 2;
		}
		part += n == PAGE && pages == 2;
	}
	close(dfd);
	*stop = 1;
	wait_children(1, "reserved");
	CHECK(accepted > 100, "only %d pages accepted", accepted);
	CHECK(refused > 0, "the reserve is never used up");

	/* Behind the end: a refused write does not move it. */
	CHECK(pwrite(fd, buf, PAGE, (off_t)(RESERVED + 5) * PAGE) < 0 &&
	      errno == ENOSPC, "write behind the end");
	CHECK(!fstat(fd, &st) && st.st_size == (off_t)RESERVED * PAGE,
	      "size after a refused write: %ld", (long)st.st_size);
	for (i = 0; i < 2 * RESERVED; i++) {
		at = i % RESERVED;
		if (i == RESERVED)
			drop_caches();
		CHECK(read_all(fd, got, PAGE, (off_t)at * PAGE, "reserved") ==
		      PAGE, "read %d", at);
		if (state[at] == 1)
			check_byte(got, PAGE, 1 + at % 251, "accepted page");
		else
			check_zeros(got, PAGE, "page without a write");
	}

	/* The refused writes are no error of what comes later, without fsync(). */
	CHECK(!ftruncate(fill, 0), "truncate filler");
	CHECK(!fsync(fill), "fsync filler");
	for (i = 0; i < RESERVED && state[i] != 2; i++)
		;
	write_all(fd, buf, PAGE, (off_t)i * PAGE, "write with space");
	CHECK(lseek(fd, 0, SEEK_DATA) >= 0, "SEEK_DATA");
	CHECK(!fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0,
			 PAGE), "punch");
	CHECK(copy_file_range(fd, &from, fill, &to, 8 * PAGE, 0) > 0, "clone");
	close(fill);
	close(fd);
	printf("RESERVED-OK accepted=%d refused=%d part=%d\n", accepted, refused,
	       part);
}

/* --- abort-ro -------------------------------------------------------- */

static void test_abort_ro(const char *dir)
{
	char p[PATH_MAX], q[PATH_MAX];
	int fd, dst;

	path_to(p, dir, "a");
	path_to(q, dir, "b");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	dst = open_ok(q, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, "hello", 5, 0, "a");
	CHECK(!fsync(fd), "fsync");

	/* Remount read-only: mutations refused, seek still works. */
	close(fd);
	close(dst);
	CHECK(!mount(NULL, dir, NULL, MS_REMOUNT | MS_RDONLY, NULL),
	      "remount ro");
	fd = open_ok(p, O_RDONLY);
	CHECK(fallocate(fd, 0, 0, PAGE) < 0 &&
	      (errno == EBADF || errno == EROFS), "ro fallocate");
	CHECK(lseek(fd, 0, SEEK_DATA) == 0, "ro SEEK_DATA");
	CHECK(lseek(fd, 0, SEEK_HOLE) == 5, "ro SEEK_HOLE");
	close(fd);

	/* Remount rw and force abort via fail_flush_after. */
	CHECK(!mount(NULL, dir, NULL, MS_REMOUNT, NULL), "remount rw");
	fd = open_ok(p, O_RDWR);
	dst = open_ok(q, O_RDWR);
	write_all(fd, "WORLD", 5, 0, "dirty");
	set_param("fail_flush_after", "1");
	CHECK(fsync(fd) < 0 && errno == EIO, "trigger abort");
	set_param("fail_flush_after", "0");
	CHECK(fallocate(fd, 0, 0, PAGE) < 0 &&
	      (errno == EIO || errno == EROFS), "aborted fallocate");
	CHECK(do_clone_range(fd, 0, dst, 0, PAGE) < 0 &&
	      (errno == EIO || errno == EROFS), "aborted clone");
	CHECK(lseek(fd, 0, SEEK_DATA) == 0, "aborted SEEK_DATA");
	close(fd);
	close(dst);
	printf("ABORT-RO-OK\n");
}

/* --- workload -------------------------------------------------------- */

#define RW_FILES	4
#define RW_MAX		(64 * PAGE)

struct rfile {
	unsigned char data[RW_MAX];
	size_t size;
	int fd;
};

static void test_workload(const char *dir, uint64_t seed, unsigned long ops)
{
	static unsigned char buf[RW_MAX], got[RW_MAX];
	struct rfile files[RW_FILES];
	unsigned long op;
	char p[PATH_MAX];
	int i;

	memset(files, 0, sizeof(files));
	seed_rng(seed);
	for (i = 0; i < RW_FILES; i++) {
		path_to(p, dir, "r%d", i);
		files[i].fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	}
	for (op = 1; op <= ops; op++) {
		struct rfile *f = &files[below(RW_FILES)];
		size_t off = below(RW_MAX - PAGE);
		size_t len = 1 + below(8 * PAGE);

		if (off + len > RW_MAX)
			len = RW_MAX - off;
		switch (below(10)) {
		case 0 ... 1:
			pattern(buf, len, seed, op, off);
			write_all(f->fd, buf, len, off, "write");
			memcpy(f->data + off, buf, len);
			if (off + len > f->size)
				f->size = off + len;
			break;
		case 2:
			CHECK(!fallocate(f->fd, 0, off, len), "falloc");
			if (off + len > f->size)
				f->size = off + len;
			break;
		case 3:
			CHECK(!fallocate(f->fd, FALLOC_FL_KEEP_SIZE, off, len),
			      "keep_size");
			break;
		case 4:
			CHECK(!fallocate(f->fd, FALLOC_FL_PUNCH_HOLE |
					 FALLOC_FL_KEEP_SIZE, off, len),
			      "punch");
			memset(f->data + off, 0, len);
			break;
		case 5:
			CHECK(!fallocate(f->fd, FALLOC_FL_ZERO_RANGE, off, len),
			      "zero");
			memset(f->data + off, 0, len);
			if (off + len > f->size)
				f->size = off + len;
			break;
		case 6: {
			/* Aligned copy_file_range for exact FUSE parity. */
			struct rfile *s = &files[below(RW_FILES)];
			loff_t so = (loff_t)below(RW_MAX / PAGE) * PAGE;
			loff_t doff = (loff_t)below(RW_MAX / PAGE) * PAGE;
			size_t clen = (1 + below(4)) * PAGE;
			loff_t src_pos, dst_pos;

			if (s == f || so >= (loff_t)s->size)
				break;
			if (so + (loff_t)clen > (loff_t)s->size)
				clen = ((s->size - so) / PAGE) * PAGE;
			if (!clen || doff + (loff_t)clen > RW_MAX)
				break;
			src_pos = so;
			dst_pos = doff;
			CHECK(copy_file_range(s->fd, &src_pos, f->fd, &dst_pos,
					      clen, 0) == (ssize_t)clen, "cfr");
			memcpy(f->data + doff, s->data + so, clen);
			if ((size_t)(doff + clen) > f->size)
				f->size = (size_t)(doff + clen);
			break;
		}
		case 7:
			len = below(RW_MAX);
			CHECK(!ftruncate(f->fd, len), "ftruncate");
			/* Behind the end of the model there are only zeros. */
			if (len < f->size)
				memset(f->data + len, 0, f->size - len);
			f->size = len;
			break;
		case 8: {
			off_t d = lseek(f->fd, off, SEEK_DATA);
			off_t h = lseek(f->fd, off, SEEK_HOLE);

			if (off >= f->size)
				CHECK(d == -1 && h == -1 && errno == ENXIO,
				      "seek past EOF");
			else
				CHECK(h >= (off_t)off && h <= (off_t)f->size,
				      "seek hole bounds");
			(void)d;
			break;
		}
		default:
			CHECK(!fsync(f->fd), "fsync");
			drop_caches();
			break;
		}
		CHECK(read_all(f->fd, got, RW_MAX, 0, "verify") == f->size &&
		      !memcmp(got, f->data, f->size), "op %lu mismatch", op);
	}
	for (i = 0; i < RW_FILES; i++)
		close(files[i].fd);
	printf("WORKLOAD-OK ops=%lu\n", ops);
}

int main(int argc, char **argv)
{
	const char *cmd = argc > 2 ? argv[1] : "";
	const char *dir = argc > 2 ? argv[2] : "";

	setvbuf(stdout, NULL, _IOLBF, 0);
	if (!strcmp(cmd, "fallocate"))
		test_fallocate(dir);
	else if (!strcmp(cmd, "seek"))
		test_seek(dir);
	else if (!strcmp(cmd, "clone"))
		test_clone(dir);
	else if (!strcmp(cmd, "dedupe"))
		test_dedupe(dir);
	else if (!strcmp(cmd, "privs-limits"))
		test_privs_limits(dir);
	else if (!strcmp(cmd, "mmap-race") && argc == 4)
		test_mmap_race(dir, atoi(argv[3]));
	else if (!strcmp(cmd, "two-inode") && argc == 4)
		test_two_inode(dir, atoi(argv[3]));
	else if (!strcmp(cmd, "full-space"))
		test_full_space(dir);
	else if (!strcmp(cmd, "reserved"))
		test_reserved(dir);
	else if (!strcmp(cmd, "abort-ro"))
		test_abort_ro(dir);
	else if (!strcmp(cmd, "workload") && argc == 5)
		test_workload(dir, strtoull(argv[3], NULL, 0),
			      strtoul(argv[4], NULL, 0));
	else
		fail("usage: see the head of vm-rw-range.c");
	return 0;
}
