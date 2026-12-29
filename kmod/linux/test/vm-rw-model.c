/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static helper for full-volume reserved-write, stale-error, and randomized
 * model tests of nxfs.ko (run-rw-model.sh).
 *
 *   reserved <dir> <seed> <flags>
 *       Writes into fallocate-reserved space on a full volume alongside
 *       optional concurrent workers. FLAGS is "-" or a subset of:
 *         s  fsync() loop on a second fd of pre
 *         S  sync() loop
 *         m  concurrent writer on a second file ("other"), first on the full
 *            volume, and then with some space that comes back
 *         e  preallocate with FALLOC_FL_KEEP_SIZE (writes extend i_size)
 *         p  partial-page writes
 *         a  ascending page order (default: shuffled)
 *
 *   old-errors <dir>
 *       Checks that a refused reserved write's mapping error does not fail
 *       subsequent fallocate/SEEK_HOLE calls, and verifies errseq reporting on
 *       old and new descriptors. Omits pwrite, SEEK_DATA, PUNCH_HOLE, and
 *       copy_file_range because vm-rw-range.c:test_reserved covers them.
 *
 *   random <dir> <seed> <ops> [flags]
 *       Randomized model test over 4 files (write, mmap, truncate, fallocate,
 *       copy_file_range, FICLONERANGE, fsync, fadvise reread, SEEK_DATA).
 *       FLAGS is "-" or a subset of:
 *         n  disable mmap operations
 *         f  start with little free space, and require ENOSPC refusals
 */
#include "vm-common.h"

#include <linux/falloc.h>
#include <linux/fs.h>
#include <setjmp.h>

#ifndef SEEK_DATA
#define SEEK_DATA	3
#endif
#ifndef SEEK_HOLE
#define SEEK_HOLE	4
#endif

#define RSV_PAGES	9000
#define RSV_OTHER_PAGES	64
#define RSV_PART_MAX	4000
#define FILL_BIG_MAX	100000
#define FILL_MID_MAX	200000
#define FILL_SMALL_MAX	100000

#define RND_FILES	4
#define RND_MAX		(6 * 1024 * 1024)
#define RND_FREE	1024	/* blocks that 'f' leaves free */

static sigjmp_buf bus_jump;
static volatile sig_atomic_t bus_armed;

static void on_bus(int sig)
{
	if (!bus_armed)
		_exit(100 + sig);
	siglongjmp(bus_jump, 1);
}

static void catch_bus(void)
{
	struct sigaction sa;

	memset(&sa, 0, sizeof(sa));
	sa.sa_handler = on_bus;
	sa.sa_flags = SA_NODEFER;
	CHECK(!sigaction(SIGBUS, &sa, NULL), "sigaction SIGBUS");
}

static bool try_store(volatile unsigned char *to, const void *from, size_t len)
{
	if (sigsetjmp(bus_jump, 0)) {
		bus_armed = 0;
		return false;
	}
	bus_armed = 1;
	memcpy((void *)to, from, len);
	bus_armed = 0;
	return true;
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

static void fill_volume(const char *dir, int *ff_out, int *fs_out,
			char *fill_path, char *small_path)
{
	static unsigned char buf[PAGE];
	int ff, fs, i, full = 0;
	ssize_t n;

	memset(buf, 0x5a, sizeof(buf));
	path_to(small_path, dir, "small");
	path_to(fill_path, dir, "fill");
	fs = open_ok(small_path, O_CREAT | O_TRUNC | O_RDWR);
	ff = open_ok(fill_path, O_CREAT | O_TRUNC | O_RDWR);

	for (i = 0; i < FILL_BIG_MAX; i++) {
		if (fallocate(ff, 0, (off_t)i * 256 * PAGE, 256 * PAGE)) {
			CHECK(errno == ENOSPC, "fill 256-page errno");
			full = 1;
			break;
		}
	}
	CHECK(full, "volume never filled during 256-page fallocate");

	full = 0;
	for (; i < FILL_MID_MAX; i++) {
		if (fallocate(ff, 0, (off_t)i * 256 * PAGE, 8 * PAGE)) {
			CHECK(errno == ENOSPC, "fill 8-page errno");
			full = 1;
			break;
		}
	}
	CHECK(full, "volume never filled during 8-page fallocate");

	full = 0;
	for (i = 0; i < FILL_SMALL_MAX; i++) {
		n = pwrite(fs, buf, PAGE, (off_t)i * 2 * PAGE);
		if (n != PAGE) {
			CHECK(n < 0 && errno == ENOSPC,
			      "fill small write gave %zd", n);
			full = 1;
			break;
		}
	}
	CHECK(full, "volume never filled during small writes");

	sync();
	*ff_out = ff;
	*fs_out = fs;
}

/* Take space until about @left blocks are free. */
static void leave_free(const char *dir, uint64_t left)
{
	char p[PATH_MAX];
	struct statfs sf;
	int fd, i;

	path_to(p, dir, "ballast");
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	for (i = 0; i < FILL_BIG_MAX; i++) {
		CHECK(!statfs(dir, &sf), "statfs %s", dir);
		if ((uint64_t)sf.f_bavail <= left)
			break;
		CHECK(!fallocate(fd, 0, (off_t)i * 16 * PAGE, 16 * PAGE),
		      "ballast with %lu blocks free",
		      (unsigned long)sf.f_bavail);
	}
	CHECK(i > 0 && i < FILL_BIG_MAX, "ballast of %d pieces", i);
	CHECK(!fsync(fd) && !close(fd), "ballast");
}

static void wait_space_back(const char *dir, uint64_t min_blocks)
{
	struct statfs sf;
	int i;

	for (i = 0; i < 100; i++) {
		sync();
		CHECK(!statfs(dir, &sf), "statfs %s", dir);
		if ((uint64_t)sf.f_bavail >= min_blocks)
			return;
		usleep(100000);
	}
	fail("space did not return (avail=%lu want>=%llu)",
	     (unsigned long)sf.f_bavail, (unsigned long long)min_blocks);
}

/* --- reserved -------------------------------------------------------- */

struct rsv_shared {
	volatile int stop;
	long fsync_calls;
	long global_syncs;
	long other_ok;
	long other_refused;
	uint64_t other_ver[RSV_OTHER_PAGES];
};

static void run_fsyncer(struct rsv_shared *sh, int fd2)
{
	while (!__atomic_load_n(&sh->stop, __ATOMIC_ACQUIRE)) {
		if (fsync(fd2))
			CHECK(errno == ENOSPC, "fsyncer failed");
		sh->fsync_calls++;
		usleep(300);
	}
	_exit(0);
}

static void run_syncer(struct rsv_shared *sh)
{
	while (!__atomic_load_n(&sh->stop, __ATOMIC_ACQUIRE)) {
		sync();
		sh->global_syncs++;
		usleep(2000);
	}
	_exit(0);
}

static void run_other_writer(struct rsv_shared *sh, int ofd, uint64_t seed)
{
	static unsigned char buf[PAGE];
	uint64_t x = 88172645463325252ULL ^ (seed << 1);
	uint64_t ver = 1;
	ssize_t n;
	int idx;

	while (!__atomic_load_n(&sh->stop, __ATOMIC_ACQUIRE)) {
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		idx = (int)(x % RSV_OTHER_PAGES);
		ver++;
		pattern(buf, PAGE, 9, ver, (uint64_t)idx * PAGE);
		n = pwrite(ofd, buf, PAGE, (off_t)idx * PAGE);
		if (n == PAGE) {
			sh->other_ver[idx] = ver;
			sh->other_ok++;
		} else {
			CHECK(n < 0 && errno == ENOSPC,
			      "other write gave %zd", n);
			sh->other_refused++;
		}
		if (!((x >> 40) & 63))
			usleep(500);
	}
	_exit(0);
}

static void verify_pre_round(int fd, int round, const unsigned char *st,
			     const uint16_t *off_in_pg,
			     const uint16_t *len_in_pg,
			     off_t expected_size)
{
	static unsigned char got[PAGE];
	int pg, lost = 0, back = 0;
	off_t pos;
	size_t want_n, o, l, k;
	ssize_t n;

	for (pg = 0; pg < RSV_PAGES; pg++) {
		pos = (off_t)pg * PAGE;
		if (pos >= expected_size)
			want_n = 0;
		else if ((off_t)PAGE < expected_size - pos)
			want_n = PAGE;
		else
			want_n = (size_t)(expected_size - pos);

		n = pread(fd, got, PAGE, pos);
		CHECK(n == (ssize_t)want_n,
		      "pre read pg %d round %d gave %zd want %zu",
		      pg, round, n, want_n);
		if (want_n < PAGE)
			memset(got + want_n, 0, PAGE - want_n);

		if (st[pg] == 1) {
			o = off_in_pg[pg];
			l = len_in_pg[pg];
			for (k = 0; k < o; k++) {
				if (got[k]) {
					lost++;
					break;
				}
			}
			if (k == o && !is_pattern(got + o, l, 7, 1,
						  (uint64_t)pos + o)) {
				lost++;
			} else if (k == o) {
				for (k = o + l; k < PAGE; k++) {
					if (got[k]) {
						lost++;
						break;
					}
				}
			}
		} else {
			for (k = 0; k < PAGE; k++) {
				if (!got[k])
					continue;
				if (st[pg] == 2)
					back++;
				else
					fail("round %d untouched pg %d nonzero"
					     " at %zu: %#x",
					     round, pg, k, got[k]);
				break;
			}
		}
	}
	CHECK(back == 0, "round %d: %d refused pages present", round, back);
	/*
	 * fsync() is no excuse: refused writes make it report ENOSPC, too, so
	 * its error does not tell whether an accepted page is gone.
	 */
	CHECK(lost == 0, "round %d: %d accepted pages lost", round, lost);
}

static void verify_other_round(int ofd, int round, const uint64_t *other_ver)
{
	static unsigned char got[PAGE];
	int i, olost = 0;

	for (i = 0; i < RSV_OTHER_PAGES; i++) {
		CHECK(read_all(ofd, got, PAGE, (off_t)i * PAGE, "other") ==
		      PAGE, "other read %d round %d", i, round);
		if (!is_pattern(got, PAGE, 9, other_ver[i],
				(uint64_t)i * PAGE))
			olost++;
	}
	CHECK(olost == 0, "other round %d: %d accepted pages lost", round,
	      olost);
}

static void test_reserved(const char *dir, uint64_t seed, const char *flags)
{
	static unsigned char buf[PAGE], got[PAGE], st[RSV_PAGES];
	static uint16_t off_in_pg[RSV_PAGES], len_in_pg[RSV_PAGES];
	static int ord[RSV_PAGES];
	char pre_p[PATH_MAX], other_p[PATH_MAX];
	char fill_p[PATH_MAX], small_p[PATH_MAX];
	const char *flags_label = flags[0] ? flags : "-";
	bool do_fsync, do_sync, do_other, ext, part, asc;
	int ofd, fd, fd2, ff, fs, nchild = 0;
	int i, j, tmp, step, no, pg;
	int accepted = 0, refused = 0;
	bool released = false;
	int e1, e2, eo1, eo2, round;
	off_t expected_size, end_off;
	struct rsv_shared *sh;
	struct stat s1, s2, ost;
	size_t o, l;
	ssize_t n;
	pid_t pid;

	for (i = 0; flags[i]; i++)
		CHECK(strchr("sSmepa-", flags[i]) != NULL,
		      "unknown reserved flag '%c'", flags[i]);
	do_fsync = !!strchr(flags, 's');
	do_sync = !!strchr(flags, 'S');
	do_other = !!strchr(flags, 'm');
	ext = !!strchr(flags, 'e');
	part = !!strchr(flags, 'p');
	asc = !!strchr(flags, 'a');

	seed_rng(seed);
	memset(st, 0, sizeof(st));
	memset(off_in_pg, 0, sizeof(off_in_pg));
	memset(len_in_pg, 0, sizeof(len_in_pg));

	sh = mmap(NULL, sizeof(*sh), PROT_READ | PROT_WRITE,
		  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	CHECK(sh != MAP_FAILED, "mmap shared state");
	memset(sh, 0, sizeof(*sh));

	path_to(other_p, dir, "other");
	ofd = open_ok(other_p, O_CREAT | O_TRUNC | O_RDWR);
	for (i = 0; i < RSV_OTHER_PAGES; i++) {
		sh->other_ver[i] = 1;
		pattern(buf, PAGE, 9, 1, (uint64_t)i * PAGE);
		write_all(ofd, buf, PAGE, (off_t)i * PAGE, "other init");
	}

	path_to(pre_p, dir, "pre");
	fd = open_ok(pre_p, O_CREAT | O_TRUNC | O_RDWR);
	fd2 = open_ok(pre_p, O_RDWR);
	CHECK(!fallocate(fd, ext ? FALLOC_FL_KEEP_SIZE : 0, 0,
			 (off_t)RSV_PAGES * PAGE), "prealloc");
	CHECK(!fsync(fd), "fsync pre");

	fill_volume(dir, &ff, &fs, fill_p, small_p);

	if (do_fsync) {
		pid = fork();
		CHECK(pid >= 0, "fork fsyncer");
		if (!pid)
			run_fsyncer(sh, fd2);
		nchild++;
	}
	if (do_sync) {
		pid = fork();
		CHECK(pid >= 0, "fork syncer");
		if (!pid)
			run_syncer(sh);
		nchild++;
	}
	if (do_other) {
		pid = fork();
		CHECK(pid >= 0, "fork other writer");
		if (!pid)
			run_other_writer(sh, ofd, seed);
		nchild++;
	}

	step = part ? 1 : 2;
	no = 0;
	for (i = 0; i < RSV_PAGES; i += step)
		ord[no++] = i;
	if (!asc) {
		for (i = no - 1; i > 0; i--) {
			j = (int)below((uint64_t)(i + 1));
			tmp = ord[i];
			ord[i] = ord[j];
			ord[j] = tmp;
		}
	}
	if (part && no > RSV_PART_MAX)
		no = RSV_PART_MAX;

	expected_size = ext ? 0 : (off_t)RSV_PAGES * PAGE;
	for (i = 0; i < no; i++) {
		/* Both writers have been refused: now let both go on. */
		if (do_other && !released && i >= no / 4 * 3) {
			CHECK(refused > 0, "reserve was never exhausted");
			for (j = 0; j < 100 && !__atomic_load_n(
				     &sh->other_refused, __ATOMIC_ACQUIRE); j++)
				usleep(100000);
			CHECK(!fallocate(ff, FALLOC_FL_PUNCH_HOLE |
					 FALLOC_FL_KEEP_SIZE, 0, 512 * PAGE),
			      "give space back");
			for (j = 0; j < 100 && !__atomic_load_n(
				     &sh->other_ok, __ATOMIC_ACQUIRE); j++)
				usleep(100000);
			released = true;
		}
		pg = ord[i];
		o = part ? (size_t)below(3000) : 0;
		l = part ? 1 + (size_t)below(1000) : PAGE;
		off_in_pg[pg] = (uint16_t)o;
		len_in_pg[pg] = (uint16_t)l;
		pattern(buf, l, 7, 1, (uint64_t)pg * PAGE + o);
		n = pwrite(fd, buf, l, (off_t)pg * PAGE + (off_t)o);
		if (n == (ssize_t)l) {
			st[pg] = 1;
			accepted++;
			end_off = (off_t)pg * PAGE + (off_t)(o + l);
			if (ext && end_off > expected_size)
				expected_size = end_off;
		} else {
			CHECK(n < 0 && errno == ENOSPC,
			      "reserved write pg %d gave %zd", pg, n);
			st[pg] = 2;
			refused++;
		}
	}

	__atomic_store_n(&sh->stop, 1, __ATOMIC_RELEASE);
	wait_children(nchild, "reserved");

	CHECK(accepted > 0, "no reserved pages accepted");
	CHECK(refused > 0, "reserve was never exhausted");
	if (do_fsync)
		CHECK(sh->fsync_calls > 0, "fsyncer never ran");
	if (do_sync)
		CHECK(sh->global_syncs > 0, "syncer never ran");
	if (do_other)
		CHECK(sh->other_ok > 0 && sh->other_refused > 0,
		      "other writer: %ld accepted, %ld refused", sh->other_ok,
		      sh->other_refused);

	CHECK(!fstat(fd, &s1), "fstat pre cached");
	CHECK(s1.st_size == expected_size, "pre cached size %lld want %lld",
	      (long long)s1.st_size, (long long)expected_size);
	e1 = fsync(fd) ? errno : 0;
	CHECK(e1 == 0 || e1 == ENOSPC, "first fsync pre errno %d", e1);
	e2 = fsync(fd) ? errno : 0;
	CHECK(e2 == 0, "second fsync pre errno %d", e2);

	for (round = 0; round < 2; round++) {
		verify_pre_round(fd, round, st, off_in_pg, len_in_pg,
				 expected_size);
		if (round == 0)
			drop_caches();
	}
	CHECK(!fstat(fd, &s2), "fstat pre after drop");
	CHECK(s2.st_size == expected_size, "pre dropped size %lld want %lld",
	      (long long)s2.st_size, (long long)expected_size);

	CHECK(!fstat(ofd, &ost), "fstat other");
	CHECK(ost.st_size == (off_t)RSV_OTHER_PAGES * PAGE,
	      "other size %lld", (long long)ost.st_size);
	eo1 = fsync(ofd) ? errno : 0;
	CHECK(eo1 == 0 || eo1 == ENOSPC, "first fsync other errno %d", eo1);
	eo2 = fsync(ofd) ? errno : 0;
	CHECK(eo2 == 0, "second fsync other errno %d", eo2);
	for (round = 0; round < 2; round++) {
		verify_other_round(ofd, round, sh->other_ver);
		if (round == 0)
			drop_caches();
	}

	CHECK(!close(ff), "close fill");
	CHECK(!unlink(fill_p), "unlink fill");
	CHECK(!close(fs), "close small");
	CHECK(!unlink(small_p), "unlink small");
	wait_space_back(dir, 1024);

	pattern(buf, PAGE, 7, 2, 0);
	CHECK(pwrite(fd, buf, PAGE, 0) == PAGE, "write after recovery");
	CHECK(lseek(fd, 0, SEEK_DATA) == 0, "SEEK_DATA after recovery");
	CHECK(!fsync(fd), "fsync after recovery");
	drop_caches();
	CHECK(read_all(fd, got, PAGE, 0, "recovery reread") == PAGE &&
	      !memcmp(got, buf, PAGE), "data after recovery");

	printf("RESERVED-MODEL-OK flags=%s accepted=%d refused=%d"
	       " other_accepted=%ld other_refused=%ld\n",
	       flags_label, accepted, refused, sh->other_ok,
	       sh->other_refused);

	CHECK(!close(fd), "close pre");
	CHECK(!close(fd2), "close pre fd2");
	CHECK(!close(ofd), "close other");
	CHECK(!munmap(sh, sizeof(*sh)), "munmap shared state");
}

/* --- old-errors ------------------------------------------------------ */

static void test_old_errors(const char *dir)
{
	static unsigned char buf[PAGE];
	char pre_p[PATH_MAX], fill_p[PATH_MAX], small_p[PATH_MAX];
	int fd, g, h, ff, fs, i, k;
	int accepted = 0, refused_at = -1;
	ssize_t n;

	path_to(pre_p, dir, "pre");
	fd = open_ok(pre_p, O_CREAT | O_TRUNC | O_RDWR);
	CHECK(!fallocate(fd, 0, 0, (off_t)RSV_PAGES * PAGE), "prealloc");
	CHECK(!fsync(fd), "fsync pre");

	fill_volume(dir, &ff, &fs, fill_p, small_p);

	memset(buf, 5, sizeof(buf));
	for (i = 0; i < RSV_PAGES; i += 2) {
		n = pwrite(fd, buf, PAGE, (off_t)i * PAGE);
		if (n == PAGE) {
			accepted++;
		} else {
			CHECK(n < 0 && errno == ENOSPC,
			      "old-errors write %d gave %zd", i, n);
			refused_at = i;
			break;
		}
	}
	CHECK(accepted > 0 && refused_at >= 0 && refused_at < RSV_PAGES,
	      "reserve never exhausted (accepted=%d refused_at=%d)",
	      accepted, refused_at);

	CHECK(!close(ff), "close fill");
	CHECK(!unlink(fill_p), "unlink fill");
	CHECK(!close(fs), "close small");
	CHECK(!unlink(small_p), "unlink small");
	wait_space_back(dir, 1024);

	/*
	 * Do not call fsync(fd) yet: mapping->wb_err holds unseen -ENOSPC from
	 * nxfs_submit_run(). Calls using nxfs_flush_range() /
	 * nxfs_unmap_and_flush() must ignore that stale error. pwrite,
	 * SEEK_DATA, PUNCH_HOLE, and copy_file_range are omitted because
	 * vm-rw-range.c:test_reserved already checks them.
	 */
	for (k = 0; k < 3; k++) {
		CHECK(!fallocate(fd, 0, (off_t)(RSV_PAGES + k) * PAGE, PAGE),
		      "round %d fallocate behind end", k);
		CHECK(!fallocate(fd, 0, 0, PAGE),
		      "round %d fallocate inside", k);
		CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE |
				 FALLOC_FL_KEEP_SIZE, 0, 4 * PAGE),
		      "round %d zero_range", k);
		CHECK(lseek(fd, 0, SEEK_HOLE) >= 0,
		      "round %d SEEK_HOLE", k);
		sync();
	}

	/*
	 * fsync() may report the refused write to a handle once, although
	 * write() has said so already. It may not go on for ever, and not reach
	 * a handle that is opened after it was reported.
	 */
	g = open_ok(pre_p, O_RDWR);
	CHECK(!fsync(g) || errno == ENOSPC, "first fsync on new handle g");
	CHECK(!fsync(g), "second fsync on new handle g");

	h = open_ok(pre_p, O_RDWR);
	CHECK(!fsync(h), "fsync on handle h opened after error seen");

	CHECK(!fsync(fd) || errno == ENOSPC, "first fsync on original fd");
	CHECK(!fsync(fd), "second fsync on original fd");

	CHECK(!fallocate(fd, 0, 0, PAGE), "fallocate inside after fsync");
	CHECK(!fallocate(fd, FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE,
			 0, 4 * PAGE), "zero_range after fsync");

	CHECK(!close(h), "close h");
	CHECK(!close(g), "close g");
	CHECK(!close(fd), "close fd");
	printf("OLD-ERRORS-OK accepted=%d refused_at=%d rounds=%d\n",
	       accepted, refused_at, 3);
}

/* --- random ---------------------------------------------------------- */

enum op_kind {
	OP_WRITE,
	OP_MMAP_WRITE,
	OP_MMAP_READ,
	OP_TRUNCATE,
	OP_PUNCH,
	OP_ZERO,
	OP_ALLOC,
	OP_COPY,
	OP_CLONE,
	OP_FSYNC,
	OP_REREAD,
	OP_SEEK,
	OP_COUNT
};

static const char *const op_names[OP_COUNT] = {
	"write",
	"mmap-write",
	"mmap-read",
	"truncate",
	"punch",
	"zero",
	"alloc",
	"copy",
	"clone",
	"fsync",
	"reread",
	"seek",
};

struct rnd_ctx {
	uint64_t seed;
	unsigned long op;
	unsigned long accepted;
	unsigned long enospc;
	unsigned long op_cnt[OP_COUNT];
	unsigned char *m[RND_FILES];
	size_t sz[RND_FILES];
	bool had_nospc[RND_FILES];
	int fd[RND_FILES];
	unsigned char *buf;
	unsigned char *rd;
};

static void rnd_check(struct rnd_ctx *ctx, int f, const char *what,
		      size_t from, size_t to)
{
	struct stat st;
	size_t len, i;
	ssize_t g;

	CHECK(!fstat(ctx->fd[f], &st),
	      "seed %llu op %lu %s file %d: fstat",
	      (unsigned long long)ctx->seed, ctx->op, what, f);
	CHECK((size_t)st.st_size == ctx->sz[f],
	      "seed %llu op %lu %s file %d: size %lld want %zu",
	      (unsigned long long)ctx->seed, ctx->op, what, f,
	      (long long)st.st_size, ctx->sz[f]);
	if (to > ctx->sz[f])
		to = ctx->sz[f];
	if (from >= to)
		return;
	len = to - from;
	g = pread(ctx->fd[f], ctx->rd, len, (off_t)from);
	CHECK(g == (ssize_t)len,
	      "seed %llu op %lu %s file %d offset %zu: read %zd want %zu",
	      (unsigned long long)ctx->seed, ctx->op, what, f, from, g, len);
	for (i = 0; i < len; i++) {
		if (ctx->rd[i] != ctx->m[f][from + i])
			fail("seed %llu op %lu %s file %d offset %zu:"
			     " got %#x want %#x",
			     (unsigned long long)ctx->seed, ctx->op, what, f,
			     from + i, ctx->rd[i], ctx->m[f][from + i]);
	}
}

static void check_refused_range(struct rnd_ctx *ctx, int f, const char *what,
				size_t min_size, size_t max_size,
				size_t chg_off, size_t chg_len,
				const unsigned char *new_buf)
{
	unsigned char old_b, new_b;
	struct stat st;
	size_t got_sz, i;
	ssize_t g;

	CHECK(!fstat(ctx->fd[f], &st),
	      "seed %llu op %lu %s file %d: fstat after ENOSPC",
	      (unsigned long long)ctx->seed, ctx->op, what, f);
	got_sz = (size_t)st.st_size;
	CHECK(got_sz >= min_size && got_sz <= max_size,
	      "seed %llu op %lu %s file %d: refused size %zu not in [%zu,%zu]",
	      (unsigned long long)ctx->seed, ctx->op, what, f,
	      got_sz, min_size, max_size);
	if (got_sz) {
		g = pread(ctx->fd[f], ctx->rd, got_sz, 0);
		CHECK(g == (ssize_t)got_sz,
		      "seed %llu op %lu %s file %d: refused read %zd want %zu",
		      (unsigned long long)ctx->seed, ctx->op, what, f,
		      g, got_sz);
		for (i = 0; i < got_sz; i++) {
			old_b = i < ctx->sz[f] ? ctx->m[f][i] : 0;
			if (i >= chg_off && i < chg_off + chg_len) {
				new_b = new_buf ? new_buf[i - chg_off] : 0;
				if (ctx->rd[i] != old_b && ctx->rd[i] != new_b)
					fail("seed %llu op %lu %s file %d"
					     " offset %zu: refused got %#x"
					     " want %#x or %#x",
					     (unsigned long long)ctx->seed,
					     ctx->op, what, f, i,
					     ctx->rd[i], old_b, new_b);
			} else if (ctx->rd[i] != old_b) {
				fail("seed %llu op %lu %s file %d offset %zu:"
				     " refused changed outside range:"
				     " got %#x want %#x",
				     (unsigned long long)ctx->seed, ctx->op,
				     what, f, i, ctx->rd[i], old_b);
			}
		}
	}
	memset(ctx->m[f], 0, RND_MAX);
	if (got_sz)
		memcpy(ctx->m[f], ctx->rd, got_sz);
	ctx->sz[f] = got_sz;
}

static void pick_range(const struct rnd_ctx *ctx, int f, size_t *off,
		       size_t *len)
{
	switch (below(4)) {
	case 0:
		*off = (size_t)below(RND_MAX);
		*len = 1 + (size_t)below(3000);
		break;
	case 1:
		*off = (size_t)below(RND_MAX / PAGE) * PAGE;
		*len = (1 + (size_t)below(64)) * PAGE;
		break;
	case 2:
		*off = (size_t)below(RND_MAX);
		*len = 1 + (size_t)below(400000);
		break;
	default:
		*off = (size_t)below(ctx->sz[f] + 1);
		*len = 1 + (size_t)below(70000);
		break;
	}
	if (*off + *len > RND_MAX)
		*len = RND_MAX - *off;
	if (!*len) {
		*off = 0;
		*len = 1;
	}
}

static void fill_nonzero(unsigned char *buf, size_t len, unsigned long op)
{
	uint64_t w;
	size_t i, take;

	if (!below(4)) {
		memset(buf, (int)((op & 0x7f) | 1), len);
		return;
	}
	for (i = 0; i < len; i += 8) {
		w = rnd() | 0x0101010101010101ULL;
		take = len - i < 8 ? len - i : 8;
		memcpy(buf + i, &w, take);
	}
}

static void do_rnd_write(struct rnd_ctx *ctx, int f, size_t o, size_t l)
{
	size_t from, max_sz;
	ssize_t g;

	fill_nonzero(ctx->buf, l, ctx->op);
	ctx->op_cnt[OP_WRITE]++;
	g = pwrite(ctx->fd[f], ctx->buf, l, (off_t)o);
	if (g < 0) {
		CHECK(errno == ENOSPC,
		      "seed %llu op %lu write file %d offset %zu",
		      (unsigned long long)ctx->seed, ctx->op, f, o);
		ctx->enospc++;
		ctx->had_nospc[f] = true;
		max_sz = o + l > ctx->sz[f] ? o + l : ctx->sz[f];
		check_refused_range(ctx, f, "write", ctx->sz[f], max_sz,
				    o, l, ctx->buf);
		return;
	}
	CHECK(g > 0 && (size_t)g <= l,
	      "seed %llu op %lu write file %d offset %zu: gave %zd len %zu",
	      (unsigned long long)ctx->seed, ctx->op, f, o, g, l);
	memcpy(ctx->m[f] + o, ctx->buf, (size_t)g);
	if (o + (size_t)g > ctx->sz[f])
		ctx->sz[f] = o + (size_t)g;
	if ((size_t)g < l) {
		ctx->enospc++;
		ctx->had_nospc[f] = true;
	} else {
		ctx->accepted++;
	}
	if (below(2)) {
		from = o > PAGE ? o - PAGE : 0;
		rnd_check(ctx, f, "write", from, o + (size_t)g + PAGE);
	}
}

static void do_rnd_mmap(struct rnd_ctx *ctx, int f, size_t o, size_t l)
{
	unsigned char *p;
	size_t a, map_len, i;

	if (!ctx->sz[f])
		return;
	if (o >= ctx->sz[f])
		o = (size_t)below(ctx->sz[f]);
	if (o + l > ctx->sz[f])
		l = ctx->sz[f] - o;
	a = (o / PAGE) * PAGE;
	map_len = l + (o - a);
	p = mmap(NULL, map_len, PROT_READ | PROT_WRITE, MAP_SHARED,
		 ctx->fd[f], (off_t)a);
	CHECK(p != MAP_FAILED,
	      "seed %llu op %lu mmap file %d offset %zu",
	      (unsigned long long)ctx->seed, ctx->op, f, o);

	if (below(3)) {
		ctx->op_cnt[OP_MMAP_WRITE]++;
		fill_nonzero(ctx->buf, l, ctx->op);
		if (!try_store(p + (o - a), ctx->buf, l)) {
			ctx->enospc++;
			CHECK(!munmap(p, map_len), "munmap after SIGBUS");
			check_refused_range(ctx, f, "mmap", ctx->sz[f],
					    ctx->sz[f], o, l, ctx->buf);
			return;
		}
		memcpy(ctx->m[f] + o, ctx->buf, l);
		ctx->accepted++;
		if (!below(4)) {
			if (msync(p, map_len, MS_SYNC)) {
				CHECK(errno == ENOSPC && ctx->had_nospc[f],
				      "seed %llu op %lu msync file %d",
				      (unsigned long long)ctx->seed,
				      ctx->op, f);
				ctx->enospc++;
				ctx->had_nospc[f] = false;
				CHECK(!msync(p, map_len, MS_SYNC),
				      "seed %llu op %lu second msync file %d",
				      (unsigned long long)ctx->seed,
				      ctx->op, f);
			} else {
				ctx->had_nospc[f] = false;
			}
		}
	} else {
		ctx->op_cnt[OP_MMAP_READ]++;
		for (i = 0; i < l; i++) {
			if (p[o - a + i] != ctx->m[f][o + i])
				fail("seed %llu op %lu mmap-read file %d"
				     " offset %zu: got %#x want %#x",
				     (unsigned long long)ctx->seed, ctx->op,
				     f, o + i, p[o - a + i],
				     ctx->m[f][o + i]);
		}
		ctx->accepted++;
	}
	CHECK(!munmap(p, map_len), "munmap");
}

static void do_rnd_truncate(struct rnd_ctx *ctx, int f)
{
	size_t to, from;
	bool needs_space;

	to = below(3) ? (size_t)below(ctx->sz[f] + 1) : (size_t)below(RND_MAX);
	ctx->op_cnt[OP_TRUNCATE]++;
	needs_space = to > ctx->sz[f] || (to % PAGE) != 0;
	if (ftruncate(ctx->fd[f], (off_t)to)) {
		CHECK(needs_space && errno == ENOSPC,
		      "seed %llu op %lu truncate file %d to %zu",
		      (unsigned long long)ctx->seed, ctx->op, f, to);
		ctx->enospc++;
		if (to > ctx->sz[f])
			check_refused_range(ctx, f, "truncate-grow",
					    ctx->sz[f], to, ctx->sz[f],
					    to - ctx->sz[f], NULL);
		else
			check_refused_range(ctx, f, "truncate-shrink",
					    to, ctx->sz[f], to,
					    ctx->sz[f] - to, NULL);
		return;
	}
	if (to < ctx->sz[f])
		memset(ctx->m[f] + to, 0, ctx->sz[f] - to);
	ctx->sz[f] = to;
	ctx->accepted++;
	from = to > 9 * PAGE ? to - 9 * PAGE : 0;
	rnd_check(ctx, f, "truncate", from, to);
}

static void do_rnd_fallocate(struct rnd_ctx *ctx, int f, size_t o, size_t l)
{
	static const int modes[] = {
		FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
		FALLOC_FL_ZERO_RANGE,
		FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE,
		0,
		FALLOC_FL_KEEP_SIZE,
	};
	static const char *const names[] = {
		"punch", "zero", "zero-keep", "alloc", "alloc-keep",
	};
	static const enum op_kind kinds[] = {
		OP_PUNCH, OP_ZERO, OP_ZERO, OP_ALLOC, OP_ALLOC,
	};
	bool keep, zeros, needs_space;
	size_t max_sz, e, from;
	int k, mode;

	k = (int)below(ARRAY_SIZE(modes));
	mode = modes[k];
	ctx->op_cnt[kinds[k]]++;
	keep = (mode & FALLOC_FL_KEEP_SIZE) != 0;
	zeros = (mode & (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE)) != 0;
	needs_space = !(k == 0 && o == 0 && (l % PAGE) == 0 &&
			l >= RND_MAX && ctx->sz[f] > 1919);
	if (fallocate(ctx->fd[f], mode, (off_t)o, (off_t)l)) {
		CHECK(needs_space && errno == ENOSPC,
		      "seed %llu op %lu %s file %d offset %zu len %zu",
		      (unsigned long long)ctx->seed, ctx->op, names[k],
		      f, o, l);
		ctx->enospc++;
		max_sz = (!keep && o + l > ctx->sz[f]) ? o + l : ctx->sz[f];
		check_refused_range(ctx, f, names[k], ctx->sz[f], max_sz,
				    zeros ? o : 0, zeros ? l : 0, NULL);
		return;
	}
	if (!keep && o + l > ctx->sz[f])
		ctx->sz[f] = o + l;
	if (zeros) {
		e = o + l < ctx->sz[f] ? o + l : ctx->sz[f];
		if (o < e)
			memset(ctx->m[f] + o, 0, e - o);
	}
	ctx->accepted++;
	from = o > 2 * PAGE ? o - 2 * PAGE : 0;
	rnd_check(ctx, f, names[k], from, o + l + 2 * PAGE);
}

static void do_rnd_copy(struct rnd_ctx *ctx, int f, size_t o, size_t l)
{
	size_t d, n, max_sz, from;
	loff_t src_pos, dst_pos;
	ssize_t g;
	int t;

	if (!ctx->sz[f])
		return;
	t = (int)below(RND_FILES);
	d = (size_t)below(RND_MAX / PAGE) * PAGE + (size_t)below(PAGE);
	if (o >= ctx->sz[f])
		o = (size_t)below(ctx->sz[f]);
	n = l;
	if (o + n > ctx->sz[f])
		n = ctx->sz[f] - o;
	if (!n || d + n > RND_MAX)
		return;
	if (t == f && d < o + n && o < d + n)
		return;

	ctx->op_cnt[OP_COPY]++;
	src_pos = (loff_t)o;
	dst_pos = (loff_t)d;
	g = copy_file_range(ctx->fd[f], &src_pos, ctx->fd[t], &dst_pos, n, 0);
	if (g < 0) {
		CHECK(errno == ENOSPC,
		      "seed %llu op %lu copy file %d->%d offset %zu->%zu",
		      (unsigned long long)ctx->seed, ctx->op, f, t, o, d);
		ctx->enospc++;
		ctx->had_nospc[t] = true;
		max_sz = d + n > ctx->sz[t] ? d + n : ctx->sz[t];
		check_refused_range(ctx, t, "copy", ctx->sz[t], max_sz,
				    d, n, ctx->m[f] + o);
		return;
	}
	CHECK(g > 0 && (size_t)g <= n,
	      "seed %llu op %lu copy file %d->%d gave %zd len %zu",
	      (unsigned long long)ctx->seed, ctx->op, f, t, g, n);
	memmove(ctx->m[t] + d, ctx->m[f] + o, (size_t)g);
	if (d + (size_t)g > ctx->sz[t])
		ctx->sz[t] = d + (size_t)g;
	if ((size_t)g < n) {
		ctx->enospc++;
		ctx->had_nospc[t] = true;
	} else {
		ctx->accepted++;
	}
	from = d > 2 * PAGE ? d - 2 * PAGE : 0;
	rnd_check(ctx, t, "copy", from, d + (size_t)g + 2 * PAGE);
}

static void do_rnd_clone(struct rnd_ctx *ctx, int f, size_t o, size_t l)
{
	size_t d, n, bcount, max_sz, from;
	int t;

	if (!ctx->sz[f])
		return;
	t = (int)below(RND_FILES);
	d = (size_t)below(RND_MAX / PAGE) * PAGE;
	if (o >= ctx->sz[f])
		o = ((size_t)below(ctx->sz[f]) / PAGE) * PAGE;
	else
		o = (o / PAGE) * PAGE;
	n = ((l + PAGE - 1) / PAGE) * PAGE;
	if (o + n > ctx->sz[f]) {
		n = ctx->sz[f] - o;
		if (d + n < ctx->sz[t] && (n % PAGE))
			n = (n / PAGE) * PAGE;
	}
	bcount = ((n + PAGE - 1) / PAGE) * PAGE;
	if (!n || d + n > RND_MAX)
		return;
	if (t == f && d < o + bcount && o < d + bcount)
		return;

	ctx->op_cnt[OP_CLONE]++;
	if (do_clone_range(ctx->fd[f], o, ctx->fd[t], d, n)) {
		CHECK(errno == ENOSPC,
		      "seed %llu op %lu clone file %d->%d offset %zu->%zu",
		      (unsigned long long)ctx->seed, ctx->op, f, t, o, d);
		ctx->enospc++;
		max_sz = d + n > ctx->sz[t] ? d + n : ctx->sz[t];
		check_refused_range(ctx, t, "clone", ctx->sz[t], max_sz,
				    d, n, ctx->m[f] + o);
		return;
	}
	memmove(ctx->m[t] + d, ctx->m[f] + o, n);
	if (d + n > ctx->sz[t])
		ctx->sz[t] = d + n;
	ctx->accepted++;
	from = d > 2 * PAGE ? d - 2 * PAGE : 0;
	rnd_check(ctx, t, "clone", from, d + n + 2 * PAGE);
}

static void do_rnd_fsync(struct rnd_ctx *ctx, int f)
{
	if (fsync(ctx->fd[f])) {
		CHECK(errno == ENOSPC && ctx->had_nospc[f],
		      "seed %llu op %lu fsync file %d",
		      (unsigned long long)ctx->seed, ctx->op, f);
		ctx->enospc++;
		ctx->had_nospc[f] = false;
		CHECK(!fsync(ctx->fd[f]),
		      "seed %llu op %lu second fsync file %d",
		      (unsigned long long)ctx->seed, ctx->op, f);
	} else {
		ctx->had_nospc[f] = false;
		ctx->accepted++;
	}
}

static void do_rnd_seek(struct rnd_ctx *ctx, int f, size_t o)
{
	size_t end_s, i;
	off_t s;

	ctx->op_cnt[OP_SEEK]++;
	s = lseek(ctx->fd[f], (off_t)o, SEEK_DATA);
	if (o >= ctx->sz[f]) {
		CHECK(s < 0 && errno == ENXIO,
		      "seed %llu op %lu SEEK_DATA past EOF file %d off %zu",
		      (unsigned long long)ctx->seed, ctx->op, f, o);
		ctx->accepted++;
		return;
	}
	if (s < 0) {
		CHECK(errno == ENXIO,
		      "seed %llu op %lu SEEK_DATA file %d off %zu",
		      (unsigned long long)ctx->seed, ctx->op, f, o);
		end_s = ctx->sz[f];
	} else {
		CHECK((size_t)s >= o && (size_t)s < ctx->sz[f],
		      "seed %llu op %lu SEEK_DATA file %d off %zu gave %lld",
		      (unsigned long long)ctx->seed, ctx->op, f, o,
		      (long long)s);
		end_s = (size_t)s;
	}
	for (i = o; i < end_s; i++) {
		if (ctx->m[f][i])
			fail("seed %llu op %lu SEEK_DATA file %d offset %zu:"
			     " skipped byte %#x (got %lld)",
			     (unsigned long long)ctx->seed, ctx->op, f, i,
			     ctx->m[f][i], (long long)s);
	}
	ctx->accepted++;
}

static void test_random(const char *dir, uint64_t seed, unsigned long ops,
			const char *flags)
{
	static struct rnd_ctx ctx;
	bool no_mmap, expect_full;
	char p[PATH_MAX];
	size_t o, l;
	int i, f, w;

	for (i = 0; flags[i]; i++)
		CHECK(strchr("nf-", flags[i]) != NULL,
		      "unknown random flag '%c'", flags[i]);
	no_mmap = !!strchr(flags, 'n');
	expect_full = !!strchr(flags, 'f');

	CHECK(ops > 0, "ops must be > 0");
	memset(&ctx, 0, sizeof(ctx));
	ctx.seed = seed;
	seed_rng(seed);
	catch_bus();

	CHECK(!mkdir(dir, 0755) || errno == EEXIST, "mkdir %s", dir);
	if (expect_full)
		leave_free(dir, RND_FREE);
	ctx.buf = malloc(RND_MAX);
	ctx.rd = malloc(RND_MAX);
	CHECK(ctx.buf && ctx.rd, "malloc buffers");
	for (i = 0; i < RND_FILES; i++) {
		path_to(p, dir, "z%d", i);
		ctx.m[i] = calloc(1, RND_MAX);
		CHECK(ctx.m[i] != NULL, "calloc model %d", i);
		ctx.fd[i] = open_ok(p, O_RDWR | O_CREAT | O_TRUNC);
	}

	for (ctx.op = 1; ctx.op <= ops; ctx.op++) {
		f = (int)below(RND_FILES);
		pick_range(&ctx, f, &o, &l);
		w = (int)below(16);
		if (w < 4) {
			do_rnd_write(&ctx, f, o, l);
		} else if (w < 7) {
			if (!no_mmap)
				do_rnd_mmap(&ctx, f, o, l);
		} else if (w == 7) {
			do_rnd_truncate(&ctx, f);
		} else if (w <= 9) {
			do_rnd_fallocate(&ctx, f, o, l);
		} else if (w == 11) {
			do_rnd_copy(&ctx, f, o, l);
		} else if (w <= 12) {
			do_rnd_clone(&ctx, f, o, l);
		} else if (w == 13) {
			ctx.op_cnt[OP_FSYNC]++;
			do_rnd_fsync(&ctx, f);
		} else if (w == 14) {
			ctx.op_cnt[OP_REREAD]++;
			CHECK(!posix_fadvise(ctx.fd[f], 0, 0,
					     POSIX_FADV_DONTNEED),
			      "fadvise reread");
			rnd_check(&ctx, f, "reread", 0, ctx.sz[f]);
			ctx.accepted++;
		} else {
			do_rnd_seek(&ctx, f, o);
		}
	}

	for (i = 0; i < OP_COUNT; i++) {
		if (no_mmap && (i == OP_MMAP_WRITE || i == OP_MMAP_READ))
			continue;
		CHECK(ctx.op_cnt[i] > 0,
		      "seed %llu: operation %s never happened",
		      (unsigned long long)seed, op_names[i]);
	}
	if (expect_full)
		CHECK(ctx.enospc > 0,
		      "seed %llu: volume never hit ENOSPC",
		      (unsigned long long)seed);

	for (i = 0; i < RND_FILES; i++) {
		rnd_check(&ctx, i, "end", 0, ctx.sz[i]);
		do_rnd_fsync(&ctx, i);
	}
	drop_caches();
	for (i = 0; i < RND_FILES; i++) {
		CHECK(!posix_fadvise(ctx.fd[i], 0, 0, POSIX_FADV_DONTNEED),
		      "final fadvise");
		rnd_check(&ctx, i, "end-after-drop", 0, ctx.sz[i]);
		CHECK(!close(ctx.fd[i]), "close z%d", i);
		free(ctx.m[i]);
	}
	free(ctx.buf);
	free(ctx.rd);

	printf("RANDOM-MODEL-OK seed=%llu ops=%lu accepted=%lu refused=%lu\n",
	       (unsigned long long)seed, ops, ctx.accepted, ctx.enospc);
}

int main(int argc, char **argv)
{
	const char *cmd = argc > 2 ? argv[1] : "";
	const char *dir = argc > 2 ? argv[2] : "";

	setvbuf(stdout, NULL, _IOLBF, 0);
	if (!strcmp(cmd, "reserved") && argc == 5)
		test_reserved(dir, strtoull(argv[3], NULL, 0), argv[4]);
	else if (!strcmp(cmd, "old-errors") && argc == 3)
		test_old_errors(dir);
	else if (!strcmp(cmd, "random") && (argc == 5 || argc == 6))
		test_random(dir, strtoull(argv[3], NULL, 0),
			    strtoul(argv[4], NULL, 0),
			    argc == 6 ? argv[5] : "-");
	else
		fail("usage: see the head of vm-rw-model.c");
	return 0;
}
