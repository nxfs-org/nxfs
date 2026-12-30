/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static helper for the tests of shared writable mappings (run-rw-mmap.sh).
 *
 *   basic <dir>            what a shared mapping promises
 *   tail <dir>             bytes stored past the end never come up
 *   grow <dir>             a store right after the file grew is kept
 *   grow-hole <dir>        a store does not count for pages that come later
 *   order <dir>            a store that saw the old size does not come up
 *   race <dir> <seconds>   stores against truncate, write, sync, drop_caches
 *   charge <dir>           pages without space, and a cut while making room
 *   killed <dir>           a task dies while a system call stores for it
 *   full <dir>             stores and namespace changes on a full volume
 *   full-crossing <dir>    one store on two pages, with space for one of them
 *   freeze <dir> <dev>     no store gets through while frozen
 *   freeze-room <dir>      a fault makes room while a freeze waits for it
 *   remount <dir>          read-only remount, normal and forced
 *   remounted <dir>        what the forced one had to keep (after a new mount)
 *   pinned <dir> <dev>     O_DIRECT reads of another disk into a mapping
 *   pinned-beside <dir> <dev>  the same, and writes to the pages beside them
 *   deleted <dir>          a mapping keeps a deleted file
 *   abort <dir>            a lost batch, seen by the holder of a mapping
 */
#include "vm-common.h"

#include <sched.h>
#include <setjmp.h>
#include <sys/syscall.h>
#include <sys/uio.h>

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

/* Store @len bytes, or report SIGBUS as false. */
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

static bool try_load(volatile unsigned char *from)
{
	bool ok = false;

	if (!sigsetjmp(bus_jump, 0)) {
		bus_armed = 1;
		(void)*from;
		ok = true;
	}
	bus_armed = 0;
	return ok;
}

static unsigned char *map_shared(int fd, size_t len)
{
	void *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);

	CHECK(m != MAP_FAILED, "mmap");
	return m;
}

static int64_t mtime_ns(int fd)
{
	struct stat st;

	CHECK(!fstat(fd, &st), "fstat");
	return st.st_mtim.tv_sec * 1000000000LL + st.st_mtim.tv_nsec;
}

static unsigned long vmstat(const char *name)
{
	int refresh = open_ok("/proc/sys/vm/stat_refresh", O_WRONLY);
	char key[64];
	unsigned long v, found = ~0UL;
	FILE *f;

	/* The counters are per CPU, and /proc/vmstat can be behind. */
	CHECK(write(refresh, "1", 1) == 1, "stat_refresh");
	close(refresh);
	f = fopen("/proc/vmstat", "r");

	CHECK(f, "vmstat");
	while (fscanf(f, "%63s %lu", key, &v) == 2)
		if (!strcmp(key, name))
			found = v;
	fclose(f);
	CHECK(found != ~0UL, "vmstat has no %s", name);
	return found;
}

/* --- basic ----------------------------------------------------------- */

static void basic(const char *dir)
{
	static unsigned char buf[64 * PAGE], got[64 * PAGE];
	struct timespec pause = { 0, 30 * 1000 * 1000 };
	unsigned char *a, *b, *c;
	char p[PATH_MAX];
	struct stat st;
	int64_t before;
	int fd, fd2, i;

	pattern(buf, sizeof(buf), 1, 1, 0);
	path_to(p, dir, "basic");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, sizeof(buf)), "ftruncate");
	a = map_shared(fd, sizeof(buf));
	/* A hole reads as zeros and takes stores. */
	for (i = 0; i < PAGE; i++)
		CHECK(!a[10 * PAGE + i], "a hole is not zero");
	memcpy(a + 3 * PAGE + 5, buf + 3 * PAGE + 5, 20 * PAGE);
	CHECK(read_all(fd, got, 20 * PAGE, 3 * PAGE + 5, p) == 20 * PAGE &&
	      !memcmp(got, buf + 3 * PAGE + 5, 20 * PAGE),
	      "read does not see a store");
	CHECK(!fstat(fd, &st) && st.st_blocks == 21 * 8,
	      "%lld blocks while dirty", (long long)st.st_blocks);
	/* A write is seen in the mapping, a second mapping sees the first. */
	b = map_shared(fd, sizeof(buf));
	write_all(fd, "written", 7, 40 * PAGE, p);
	CHECK(!memcmp(a + 40 * PAGE, "written", 7) &&
	      !memcmp(b + 40 * PAGE, "written", 7), "a mapping misses a write");
	a[50 * PAGE] = 'x';
	CHECK(b[50 * PAGE] == 'x', "two mappings differ");
	/* So does another process. */
	if (!fork()) {
		b[51 * PAGE] = 'y';
		_exit(a[50 * PAGE] == 'x' ? 0 : 1);
	}
	wait_children(1, "basic");
	CHECK(a[51 * PAGE] == 'y', "a store of a child is missing");
	memcpy(a, buf, sizeof(buf));

	/* msync moves the data to the disk, and the first store after it the
	 * time of the file. */
	CHECK(!msync(a, sizeof(buf), MS_SYNC), "msync");
	before = mtime_ns(fd);
	nanosleep(&pause, NULL);
	(void)*(volatile unsigned char *)a;
	CHECK(mtime_ns(fd) == before, "a load changed mtime");
	*(volatile unsigned char *)a = buf[0];
	CHECK(mtime_ns(fd) > before, "a store after msync left mtime");
	CHECK(!munmap(a, sizeof(buf)) && !munmap(b, sizeof(buf)), "munmap");
	CHECK(!fsync(fd), "fsync");
	drop_caches();
	CHECK(read_all(fd, got, sizeof(got), 0, p) == sizeof(buf) &&
	      !memcmp(got, buf, sizeof(buf)), "data from the disk");
	CHECK(!fstat(fd, &st) && st.st_blocks == 64 * 8, "%lld blocks",
	      (long long)st.st_blocks);

	/* mprotect may turn a read-only mapping of O_RDWR into a writable one,
	 * also for a page that is mapped already. */
	c = mmap(NULL, 2 * PAGE, PROT_READ, MAP_SHARED, fd, 0);
	CHECK(c != MAP_FAILED, "mmap");
	CHECK(c[0] == buf[0], "data");
	CHECK(!mprotect(c, 2 * PAGE, PROT_READ | PROT_WRITE), "mprotect");
	memset(c, 'm', PAGE + 10);
	CHECK(pread(fd, got, 1, PAGE + 9) == 1 && got[0] == 'm', "mprotect");
	munmap(c, 2 * PAGE);
	/* One of O_RDONLY may not. */
	fd2 = open_ok(p, O_RDONLY);
	CHECK(mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd2, 0) ==
	      MAP_FAILED && errno == EACCES, "writable mapping of O_RDONLY");
	close(fd2);

	/* A private mapping still keeps its changes to itself. */
	c = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	CHECK(c != MAP_FAILED, "mmap");
	memset(c, 'p', PAGE);
	CHECK(pread(fd, got, 1, 0) == 1 && got[0] == 'm', "private mapping");
	munmap(c, PAGE);

	/* The mapping as buffer of read and write, also of the same file. */
	memcpy(got, buf, sizeof(buf));
	a = map_shared(fd, sizeof(buf));
	write_all(fd, buf, sizeof(buf), 0, p);
	write_all(fd, a, 8 * PAGE + 100, 30 * PAGE + 50, "own mapping");
	memcpy(got + 30 * PAGE + 50, buf, 8 * PAGE + 100);
	CHECK(!memcmp(a, got, sizeof(got)), "write from the own mapping");
	path_to(p, dir, "basic2");
	fd2 = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd2, buf, sizeof(buf), 0, p);
	CHECK(read_all(fd2, a, sizeof(buf), 0, p) == sizeof(buf) &&
	      !memcmp(a, buf, sizeof(buf)), "read into a mapping");
	CHECK(!msync(a, sizeof(buf), MS_SYNC), "msync");
	munmap(a, sizeof(buf));
	drop_caches();
	CHECK(read_all(fd, got, sizeof(got), 0, p) == sizeof(buf) &&
	      !memcmp(got, buf, sizeof(buf)), "data read into a mapping");

	/* Outside the file: SIGBUS, for loads and stores. */
	a = map_shared(fd, sizeof(buf));
	CHECK(!ftruncate(fd, PAGE + 100), "ftruncate");
	CHECK(try_store(a + PAGE + 4000, "z", 1), "a store in the last page");
	CHECK(!try_store(a + 2 * PAGE, "z", 1) && !try_load(a + 9 * PAGE),
	      "past the end");
	CHECK(!ftruncate(fd, PAGE), "ftruncate");
	CHECK(try_store(a + PAGE - 1, "z", 1) && !try_store(a + PAGE, "z", 1),
	      "the end at a page boundary");
	CHECK(!ftruncate(fd, 0) && !try_store(a, "z", 1), "an empty file");
	CHECK(!ftruncate(fd, 3 * PAGE) && try_store(a + 2 * PAGE, "z", 1) &&
	      !a[0] && !a[PAGE - 1] && !a[PAGE], "a file that grew again");
	munmap(a, sizeof(buf));
	close(fd);
	close(fd2);
	printf("BASIC-OK\n");
}

/* --- tail ------------------------------------------------------------ */

#define TAIL	100	/* the size of the file: a part of its first page */

static int tail_file(const char *dir, const char *name, unsigned char **map)
{
	static unsigned char data[TAIL];
	char p[PATH_MAX];
	int fd;

	memset(data, 'd', sizeof(data));
	path_to(p, dir, "%s", name);
	fd = open_ok(p, O_CREAT | O_TRUNC | O_RDWR);
	write_all(fd, data, TAIL, 0, name);
	*map = map_shared(fd, 4 * PAGE);
	memset(*map + TAIL, 0xaa, PAGE - TAIL);
	return fd;
}

/* The file must be data, zeros up to @hole_end, and nothing of 0xaa. */
static void tail_check(int fd, const char *name, size_t hole_end)
{
	static unsigned char got[8 * PAGE];
	int pass;

	for (pass = 0; pass < 2; pass++) {
		size_t i, n = read_all(fd, got, sizeof(got), 0, name);

		CHECK(n >= hole_end, "%s: %zu bytes", name, n);
		for (i = 0; i < n; i++)
			CHECK(i < TAIL ? got[i] == 'd' :
			      i < hole_end ? !got[i] : got[i] != 0xaa,
			      "%s: byte %zu is %#x, %s", name, i, got[i],
			      pass ? "on the disk" : "in the cache");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
}

static void tail(const char *dir)
{
	unsigned char *m;
	int fd, synced, i;
	char name[64];

	/*
	 * Each way to grow, right after the stores, and after writeback has
	 * cleaned the page (synced), and with more stores after that (2).
	 */
	for (synced = 0; synced < 3; synced++) {
#define PREPARE(what) do { \
		snprintf(name, sizeof(name), "tail-%s-%d", what, synced); \
		fd = tail_file(dir, name, &m); \
		if (synced) \
			CHECK(!msync(m, PAGE, MS_SYNC), "msync"); \
		if (synced == 2) \
			memset(m + TAIL + 9, 0xaa, 2000); \
	} while (0)
		PREPARE("truncate");
		CHECK(!ftruncate(fd, 3 * PAGE), "ftruncate");
		tail_check(fd, name, 3 * PAGE);
		munmap(m, 4 * PAGE);
		close(fd);

		PREPARE("truncate-in-page");
		CHECK(!ftruncate(fd, 2000), "ftruncate");
		tail_check(fd, name, 2000);
		munmap(m, 4 * PAGE);
		close(fd);

		PREPARE("write-next-page");
		write_all(fd, "x", 1, 2 * PAGE, name);
		tail_check(fd, name, 2 * PAGE);
		munmap(m, 4 * PAGE);
		close(fd);

		PREPARE("write-in-page");
		write_all(fd, "x", 1, 500, name);
		tail_check(fd, name, 500);
		munmap(m, 4 * PAGE);
		close(fd);

		/* Shrink and grow, by a process that does not map the file. */
		PREPARE("shrink-grow");
		munmap(m, 4 * PAGE);
		CHECK(!ftruncate(fd, TAIL) && !ftruncate(fd, 3000),
		      "ftruncate");
		tail_check(fd, name, 3000);
		close(fd);

		/* A new mapping of a file that was written back: zeros, also
		 * with the page still in the cache. */
		PREPARE("remap");
		CHECK(!msync(m, PAGE, MS_SYNC), "msync");
		munmap(m, 4 * PAGE);
		m = map_shared(fd, 4 * PAGE);
		for (i = TAIL; i < PAGE; i++)
			CHECK(!m[i], "%s: byte %d past the end is %#x", name, i,
			      m[i]);
		munmap(m, 4 * PAGE);
		close(fd);

		/* Never on the disk: a new mapping after the cache is gone. */
		PREPARE("reload");
		munmap(m, 4 * PAGE);
		CHECK(!fsync(fd), "fsync");
		drop_caches();
		CHECK(!ftruncate(fd, PAGE), "ftruncate");
		tail_check(fd, name, PAGE);
		close(fd);
	}
	printf("TAIL-OK\n");
}

/* --- grow ------------------------------------------------------------ */

/*
 * One process extends the file from the middle of its first page with a write
 * further on. The second stores into that page all the time, and once it sees
 * the new size, also behind the old end. The third takes write faults on the
 * page all the time. No fault may work with the old size and wipe that store.
 */
struct grow {
	volatile int stop;
	volatile uint32_t round, stored, faults;
};

static void grow(const char *dir)
{
	struct grow *g = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
			      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	char p[PATH_MAX];
	uint32_t round, f;
	uint64_t v;
	int fd;

	CHECK(g != MAP_FAILED, "mmap");
	path_to(p, dir, "grow");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, TAIL), "ftruncate");
	if (!fork()) {
		volatile unsigned char *m = map_shared(fd, PAGE);

		for (round = 0; !g->stop;) {
			struct stat st;

			m[10]++;
			if (g->round == round || fstat(fd, &st) ||
			    st.st_size < 2 * PAGE)
				continue;
			round = g->round;
			*(volatile uint64_t *)(m + 512) = round;
			g->stored = round;
		}
		_exit(0);
	}
	if (!fork()) {
		volatile unsigned char *m = map_shared(fd, PAGE);

		while (!g->stop) {
			CHECK(!madvise((void *)m, PAGE, MADV_DONTNEED),
			      "madvise");
			m[20]++;
			g->faults++;
		}
		_exit(0);
	}
	for (round = 1; round <= 3000; round++) {
		CHECK(!ftruncate(fd, TAIL), "ftruncate");
		usleep(round % 50);
		g->round = round;
		CHECK(pwrite(fd, "x", 1, 2 * PAGE) == 1, "pwrite");
		while (g->stored != round)
			sched_yield();
		/* The faults that were under way have ended after two more. */
		for (f = g->faults; g->faults - f < 2;)
			sched_yield();
		CHECK(pread(fd, &v, 8, 512) == 8 && v == round,
		      "round %u: the store after the file grew is %llu", round,
		      (unsigned long long)v);
	}
	g->stop = 1;
	wait_children(2, "grow");
	close(fd);
	printf("GROW-OK faults=%u\n", g->faults);
}

static blkcnt_t blocks_after_sync(int fd)
{
	struct stat st;

	CHECK(!fsync(fd) && !fstat(fd, &st), "fsync, fstat");
	return st.st_blocks / 8;
}

/*
 * A large folio whose first page is stored to through a mapping, while the
 * file ends behind that page. Then the file grows over the rest of the folio,
 * which nobody has written: it stays a hole, and no space was promised for it.
 */
static void grow_hole(const char *dir)
{
	enum { FOLIO = 65536 };
	static unsigned char buf[FOLIO], back[FOLIO];
	unsigned char *m;
	char q[PATH_MAX];
	int how, fd;

	for (how = 0; how < 4; how++) {
		char name[32], p[PATH_MAX];
		size_t i, written;

		snprintf(name, sizeof(name), "hole-%d", how);
		path_to(p, dir, name);
		fd = open_ok(p, O_CREAT | O_RDWR);
		memset(buf, 'a', sizeof(buf));
		CHECK(pwrite(fd, buf, FOLIO, 0) == FOLIO, "write");
		/* Page 0 is dirty, so the kernel does not split the folio. */
		CHECK(!ftruncate(fd, how == 1 ? 100 : 4096), "cut");
		m = map_shared(fd, FOLIO);
		m[7] = 'm';
		written = 4096;
		if (how < 2) {
			CHECK(!ftruncate(fd, FOLIO), "grow");
		} else if (how == 2) {
			/* A hole of 14 pages, and one page. */
			CHECK(pwrite(fd, buf, 4096, FOLIO - 4096) == 4096,
			      "write behind a hole");
			written += 4096;
		} else {
			CHECK(pwrite(fd, buf, 4096, 4096) == 4096, "append");
			CHECK(!ftruncate(fd, FOLIO), "grow");
			written += 4096;
		}
		CHECK((size_t)blocks_after_sync(fd) == written / 4096,
		      "how %d: %ld blocks", how, (long)blocks_after_sync(fd));
		/* A store after that counts, wherever it is. */
		m[5 * 4096 + 1] = 'n';
		CHECK(!msync(m, FOLIO, MS_SYNC), "msync");
		CHECK(!munmap(m, FOLIO), "munmap");
		CHECK(!posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED), "fadvise");
		CHECK(pread(fd, back, FOLIO, 0) == FOLIO, "read");
		memset(buf, 0, sizeof(buf));
		memset(buf, 'a', how == 1 ? 100 : 4096);
		if (how == 2)
			memset(buf + FOLIO - 4096, 'a', 4096);
		if (how == 3)
			memset(buf + 4096, 'a', 4096);
		buf[7] = 'm';
		buf[5 * 4096 + 1] = 'n';
		for (i = 0; i < FOLIO; i++)
			CHECK(back[i] == buf[i], "how %d: byte %zu is %d", how,
			      i, back[i]);
		close(fd);
	}

	/* A cut leaves only pages that have not changed: their data stays. */
	path_to(q, dir, "cut");
	fd = open_ok(q, O_CREAT | O_RDWR);
	memset(buf, 'a', sizeof(buf));
	CHECK(pwrite(fd, buf, FOLIO, 0) == FOLIO && !fsync(fd), "write");
	CHECK(pwrite(fd, "b", 1, 3 * 4096) == 1, "write a page");
	CHECK(!ftruncate(fd, 2 * 4096 + 50), "cut");
	CHECK(blocks_after_sync(fd) == 3, "blocks");
	CHECK(!ftruncate(fd, FOLIO), "grow");
	CHECK(!posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED), "fadvise");
	CHECK(pread(fd, back, FOLIO, 0) == FOLIO, "read");
	memset(buf + 2 * 4096 + 50, 0, FOLIO - 2 * 4096 - 50);
	CHECK(!memcmp(buf, back, FOLIO), "data after the cut");
	close(fd);
}

/* --- order ----------------------------------------------------------- */

/*
 * One process stores past the end of the file and looks at the size after each
 * store. If that was still the old one, the store came before the file grew,
 * and may not be seen in it. Each store has a number and a place of its own;
 * @before is the last one that saw the old size. The page is sometimes gone
 * from the cache, so that the store has to bring it back.
 */
struct order {
	volatile int stop;
	volatile uint32_t round, ready, ended;
	volatile uint64_t before;
};

#define O_SLOTS	((off_t)(PAGE - 512) / 8)

static void order_storer(int fd, struct order *o)
{
	unsigned char *page = map_shared(fd, PAGE);
	volatile uint64_t *m = (uint64_t *)(page + 512);
	uint32_t round = 0;
	uint64_t n = 0;

	while (!o->stop) {
		struct stat st;

		if (o->round == round) {
			sched_yield();
			continue;
		}
		round = o->round;
		o->before = n;
		o->ready = round;
		do {
			n++;
			m[n % O_SLOTS] = n;
			CHECK(!fstat(fd, &st), "fstat");
			if (st.st_size == TAIL)
				o->before = n;
		} while (st.st_size == TAIL);
		/* A page that nobody maps can leave the cache. */
		if (round % 4 == 2)
			CHECK(!madvise(page, PAGE, MADV_DONTNEED), "madvise");
		o->ended = round;
	}
	_exit(0);
}

static void order(const char *dir)
{
	struct order *o = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
			       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	static const char *const ways[] = { "ftruncate", "a write further on",
					    "a write in the page" };
	uint64_t slots[PAGE / 8];
	char p[PATH_MAX];
	uint32_t round;
	int fd, i;

	CHECK(o != MAP_FAILED, "mmap");
	path_to(p, dir, "order");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, TAIL), "ftruncate");
	if (!fork())
		order_storer(fd, o);
	seed_rng(12);
	for (round = 1; round <= 6000; round++) {
		int way = round % 3;

		CHECK(!ftruncate(fd, TAIL), "ftruncate");
		if (round % 4 == 3) {
			CHECK(!fdatasync(fd), "fdatasync");
			drop_caches();
		}
		o->round = round;
		while (o->ready != round)
			sched_yield();
		usleep(below(40));
		if (way == 0)
			CHECK(!ftruncate(fd, 2 * PAGE), "ftruncate");
		else
			CHECK(pwrite(fd, "x", 1, way == 1 ? 2 * PAGE :
				     PAGE - 1) == 1, "pwrite");
		while (o->ended != round)
			sched_yield();
		CHECK(pread(fd, slots, O_SLOTS * 8, 512) >= O_SLOTS * 8 - 1,
		      "pread");
		if (way == 2)		/* its last byte is the "x" */
			slots[O_SLOTS - 1] = 0;
		for (i = 0; i < O_SLOTS; i++)
			CHECK(!slots[i] || slots[i] > o->before,
			      "round %u, %s: store %llu came up, but %llu still saw the old size",
			      round, ways[way], (unsigned long long)slots[i],
			      (unsigned long long)o->before);
	}
	o->stop = 1;
	o->round = round;
	wait_children(1, "order");
	close(fd);
	printf("ORDER-OK\n");
}

/* --- race ------------------------------------------------------------ */

#define R_PAGES	16
#define R_MAP	(R_PAGES * PAGE)

/*
 * Every word stored tells its place, so data that comes up elsewhere, or after
 * the file was cut, is seen. @gen counts the cuts to zero: words of an older
 * generation may not come back. @doing tells which one a storer works for.
 */
#define R_STORERS 4
#define R_IDLE	~0U

struct race {
	volatile int stop, pause;
	volatile uint32_t gen;
	volatile uint32_t doing[R_STORERS];
	volatile uint64_t stores, buses;
};

static struct race *new_race(void)
{
	struct race *r = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
			      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	int i;

	CHECK(r != MAP_FAILED, "mmap");
	for (i = 0; i < R_STORERS; i++)
		r->doing[i] = R_IDLE;
	return r;
}

static uint64_t race_word(uint32_t gen, uint32_t off)
{
	return (uint64_t)gen << 32 | off | 1;
}

static void race_storer(int fd, struct race *r, int id)
{
	unsigned char *m = map_shared(fd, R_MAP);

	catch_bus();
	seed_rng(id + 1);
	while (!r->stop) {
		uint32_t off = below(R_MAP / 8) * 8, gen = r->gen;
		uint64_t w = race_word(gen, off);

		__atomic_store_n(&r->doing[id], gen, __ATOMIC_SEQ_CST);
		if (__atomic_load_n(&r->gen, __ATOMIC_SEQ_CST) != gen)
			continue;
		if (try_store(m + off, &w, 8))
			__atomic_fetch_add(&r->stores, 1, __ATOMIC_RELAXED);
		else
			__atomic_fetch_add(&r->buses, 1, __ATOMIC_RELAXED);
		__atomic_store_n(&r->doing[id], R_IDLE, __ATOMIC_SEQ_CST);
	}
	_exit(0);
}

static void race_check(const unsigned char *buf, size_t len, uint32_t least,
		       const char *what)
{
	size_t off;

	for (off = 0; off + 8 <= len; off += 8) {
		uint64_t w;

		memcpy(&w, buf + off, 8);
		if (!w)
			continue;
		CHECK((uint32_t)w == (off | 1) && w >> 32 >= least,
		      "%s: offset %zu holds %#llx, generation %u is over", what,
		      off, (unsigned long long)w, least);
	}
}

static void race(const char *dir, int seconds)
{
	static unsigned char cached[R_MAP], disk[R_MAP];
	static const int sizes[] = { 0, 104, 4096, 4104, 20000, 65536 };
	struct race *r = new_race();
	time_t end = time(NULL) + seconds;
	unsigned long cuts = 0, checks = 0;
	char p[PATH_MAX];
	size_t n, m;
	int fd, i;

	path_to(p, dir, "race");
	fd = open_ok(p, O_CREAT | O_RDWR);
	for (i = 0; i < 4; i++)
		if (!fork())
			race_storer(fd, r, i);
	if (!fork()) {	/* writeback, reclaim and compaction all the time */
		seed_rng(77);
		while (!r->stop) {
			if (below(2))
				fdatasync(fd);
			else
				drop_caches();
			usleep(below(300));
		}
		_exit(0);
	}
	seed_rng(5);
	while (time(NULL) < end) {
		uint32_t gen = r->gen;
		int size = sizes[below(ARRAY_SIZE(sizes))];

		CHECK(!ftruncate(fd, size), "ftruncate");
		cuts++;
		if (!size) {
			/* Wait for the last stores of the old generation. */
			__atomic_store_n(&r->gen, gen + 1, __ATOMIC_SEQ_CST);
			for (i = 0; i < R_STORERS; i++)
				while (r->doing[i] == gen)
					sched_yield();
			CHECK(!ftruncate(fd, 0), "ftruncate");
			if (below(2)) {
				uint64_t w = race_word(gen + 1, 8 * PAGE);

				write_all(fd, &w, 8, 8 * PAGE, "race");
			}
			CHECK(!ftruncate(fd, R_MAP), "ftruncate");
			n = read_all(fd, cached, R_MAP, 0, "race");
			race_check(cached, n, gen + 1, "race");
			checks++;
		}
		if (!below(4))
			usleep(below(500));
	}
	r->stop = 1;
	wait_children(5, "race");
	/* What the cache shows is what the disk gets. */
	CHECK(!ftruncate(fd, R_MAP - 1000), "ftruncate");
	n = read_all(fd, cached, R_MAP, 0, "race");
	CHECK(!fsync(fd), "fsync");
	drop_caches();
	m = read_all(fd, disk, R_MAP, 0, "race");
	CHECK(n == m && !memcmp(cached, disk, n), "cache and disk differ");
	race_check(disk, n, r->gen, "the disk");
	printf("RACE-OK stores=%llu buses=%llu cuts=%lu checks=%lu\n",
	       (unsigned long long)r->stores, (unsigned long long)r->buses, cuts,
	       checks);
}

/* --- charge ---------------------------------------------------------- */

static void charge(const char *dir)
{
	static unsigned char buf[8 * PAGE], got[8 * PAGE];
	struct race *r;
	unsigned char *m;
	char p[PATH_MAX];
	struct statvfs v0, v1;
	int fd, i;

	catch_bus();
	pattern(buf, sizeof(buf), 4, 4, 0);
	path_to(p, dir, "charge");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, sizeof(buf)), "ftruncate");
	m = map_shared(fd, sizeof(buf));
	/* Page 0 has its space: a store needs none, however full it is. */
	write_all(fd, buf, PAGE, 0, p);
	set_param("fail_charge", "1");
	CHECK(try_store(m, buf, PAGE), "SIGBUS for a page that has its space");
	CHECK(try_store(m + 1, buf + 1, 1), "a second store");
	/* Page 1 has none: SIGBUS, no hang, and nothing is changed. */
	CHECK(!try_store(m + PAGE, "zz", 2), "a store without space");
	CHECK(!try_store(m + PAGE, "zz", 2), "a second store without space");
	CHECK(pwrite(fd, "zz", 2, PAGE) < 0 && errno == ENOSPC, "pwrite");
	set_param("fail_charge", "0");
	CHECK(try_load(m + PAGE) && !m[PAGE], "the page has changed");
	CHECK(try_store(m + PAGE, buf + PAGE, 7 * PAGE), "with space again");
	CHECK(!msync(m, sizeof(buf), MS_SYNC), "msync");
	drop_caches();
	CHECK(read_all(fd, got, sizeof(got), 0, p) == sizeof(got) &&
	      !memcmp(got, buf, sizeof(got)), "data");
	munmap(m, sizeof(buf));

	/*
	 * Every first store makes room before it gets its page, while the file
	 * is cut: no charge may be lost or left (umount checks that).
	 */
	sync();
	CHECK(!statvfs(dir, &v0), "statvfs");
	r = new_race();
	set_param("fail_charge", "2");
	for (i = 0; i < 4; i++)
		if (!fork())
			race_storer(fd, r, i);
	seed_rng(9);
	for (i = 0; i < 40000; i++) {
		CHECK(!ftruncate(fd, i % 2 ? 0 : R_MAP), "ftruncate");
		if (below(3))
			usleep(below(60));
	}
	r->stop = 1;
	wait_children(4, "charge");
	set_param("fail_charge", "0");
	CHECK(r->stores > 100 && r->buses > 100, "%llu stores, %llu buses",
	      (unsigned long long)r->stores, (unsigned long long)r->buses);
	CHECK(!ftruncate(fd, 0) && !unlink(p) && !close(fd), "remove");
	for (i = 0; i < 100; i++) {	/* reclaim takes a moment */
		sync();
		CHECK(!statvfs(dir, &v1), "statvfs");
		if (v1.f_bfree >= v0.f_bfree)
			break;
		usleep(100000);
	}
	/* A charge that is lost shows here, too: f_bfree leaves it out. */
	CHECK(v1.f_bfree >= v0.f_bfree, "%lu free blocks became %lu",
	      (unsigned long)v0.f_bfree, (unsigned long)v1.f_bfree);
	printf("CHARGE-OK stores=%llu buses=%llu\n",
	       (unsigned long long)r->stores, (unsigned long long)r->buses);
}

/* --- killed ---------------------------------------------------------- */

/*
 * read(2) into a mapping without space: the kernel itself takes the fault, and
 * makes room in it. A signal that comes then must end the task, not leave it
 * in an endless fault that nothing can kill.
 */
static void killed(const char *dir)
{
	char p[PATH_MAX];
	int fd, zero, i, t, status;
	unsigned char *m;

	path_to(p, dir, "killed");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, 64 * PAGE), "ftruncate");
	zero = open_ok("/dev/zero", O_RDONLY);
	m = map_shared(fd, 64 * PAGE);
	set_param("fail_charge", "1");
	CHECK(read(zero, m, PAGE) < 0 && errno == EFAULT,
	      "read into a page without space");
	seed_rng(8);
	for (i = 0; i < 200; i++) {
		pid_t pid = fork();

		CHECK(pid >= 0, "fork");
		if (!pid)
			for (;;)
				if (read(zero, m + (rnd() % 64) * PAGE, 8) > 0)
					_exit(1);
		usleep(below(3000));
		CHECK(!kill(pid, SIGKILL), "kill");
		for (t = 0; waitpid(pid, &status, WNOHANG) != pid; t++) {
			CHECK(t < 1000, "round %d: a killed task lives on", i);
			usleep(10000);
		}
		CHECK(WIFSIGNALED(status), "status %#x", status);
	}
	set_param("fail_charge", "0");
	CHECK(read(zero, m, PAGE) == PAGE, "read with space again");
	munmap(m, 64 * PAGE);
	close(fd);
	close(zero);
	printf("KILLED-OK\n");
}

/* --- full ------------------------------------------------------------ */

#define F_FILES	4
#define F_PAGES	8192

struct full {
	volatile int stop;
	volatile uint32_t renames, creates, refused;
	unsigned char page[F_FILES][F_PAGES];	/* version stored, 0: none */
};

static void full_storer(const char *dir, struct full *f, int id)
{
	unsigned char buf[PAGE], *m;
	char p[PATH_MAX];
	int fd, bus = 0;

	catch_bus();
	seed_rng(id + 40);
	path_to(p, dir, "full%d", id);
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, (off_t)F_PAGES * PAGE), "ftruncate");
	m = map_shared(fd, (size_t)F_PAGES * PAGE);
	while (bus < 200) {
		unsigned int pg = below(F_PAGES);
		unsigned char ver = f->page[id][pg] % 200 + 1;

		pattern(buf, PAGE, id, ver, (off_t)pg * PAGE);
		if (try_store(m + (size_t)pg * PAGE, buf, PAGE))
			f->page[id][pg] = ver;
		else
			bus++;
	}
	/* Every store that went through has its space. */
	CHECK(!msync(m, (size_t)F_PAGES * PAGE, MS_SYNC),
	      "msync on the full volume");
	CHECK(!fsync(fd), "fsync on the full volume");
	_exit(0);
}

static void full_namespace(const char *dir, struct full *f, int id)
{
	char p[PATH_MAX], q[PATH_MAX];
	uint32_t i, made = 0;

	for (i = 0; !f->stop; i++) {
		int fd;

		path_to(p, dir, "ns%d-%u", id, i % 50);
		path_to(q, dir, "ns%d-moved%u", id, i % 50);
		fd = open(p, O_CREAT | O_RDWR, 0644);
		if (fd < 0) {
			CHECK(errno == ENOSPC, "create %s", p);
			__atomic_fetch_add(&f->refused, 1, __ATOMIC_RELAXED);
		} else {
			made++;
			__atomic_fetch_add(&f->creates, 1, __ATOMIC_RELAXED);
			CHECK(!ftruncate(fd, 0), "ftruncate(0), full volume");
			close(fd);
			if (!rename(p, q))
				__atomic_fetch_add(&f->renames, 1,
						   __ATOMIC_RELAXED);
			else
				CHECK(errno == ENOSPC, "rename");
		}
		if (i % 50 > 25) {
			path_to(q, dir, "ns%d-moved%u", id, i % 50 - 20);
			CHECK(!unlink(q) || errno == ENOENT,
			      "unlink on a full volume");
		}
	}
	_exit(0);
}

static void full(const char *dir)
{
	struct full *f = mmap(NULL, sizeof(*f), PROT_READ | PROT_WRITE,
			      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	static unsigned char buf[PAGE];
	unsigned long pages = 0;
	char p[PATH_MAX];
	int i, pg, pass, fd;
	pid_t ns[F_FILES];

	CHECK(f != MAP_FAILED, "mmap");
	for (i = 0; i < F_FILES; i++) {
		ns[i] = fork();
		if (!ns[i])
			full_namespace(dir, f, i);
	}
	for (i = 0; i < F_FILES; i++)
		if (!fork())
			full_storer(dir, f, i);
	wait_children(F_FILES, "full");
	f->stop = 1;
	wait_children(F_FILES, "full");
	(void)ns;
	for (pass = 0; pass < 2; pass++) {
		for (i = 0; i < F_FILES; i++) {
			path_to(p, dir, "full%d", i);
			fd = open_ok(p, O_RDONLY);
			for (pg = 0; pg < F_PAGES; pg++) {
				static const unsigned char zero[PAGE];
				unsigned char ver = f->page[i][pg];

				CHECK(read_all(fd, buf, PAGE,
					       (off_t)pg * PAGE, p) == PAGE,
				      "short read");
				CHECK(ver ? is_pattern(buf, PAGE, i, ver,
						       (off_t)pg * PAGE) :
				      !memcmp(buf, zero, PAGE),
				      "%s page %d is not version %u", p, pg,
				      ver);
				pages += ver && !pass;
			}
			close(fd);
		}
		sync();
		drop_caches();
	}
	CHECK(pages > 500 && f->creates > 50, "%lu pages, %u creates", pages,
	      f->creates);
	for (i = 0; i < F_FILES; i++) {
		path_to(p, dir, "full%d", i);
		CHECK(!unlink(p), "unlink on a full volume");
	}
	printf("FULL-OK pages=%lu creates=%u refused=%u renames=%u\n", pages,
	       f->creates, f->refused, f->renames);
}

/* --- full-crossing --------------------------------------------------- */

struct crossing_word {
	uint64_t v;
} __attribute__((packed, may_alias));

/*
 * A store that lies on two pages needs both at once. On a volume with space for
 * one dirty page, making room for one side writes the other one back: the task
 * must get both or SIGBUS, and not fault for ever. The free space grows by one
 * block from step to step, so that some steps meet that amount.
 */
static void full_crossing(const char *dir)
{
	static const unsigned char page[PAGE] = { 1 };
	unsigned int step, stored = 0, refused = 0;
	char p[PATH_MAX], q[PATH_MAX];
	unsigned char *m, got[8];
	int fd, ballast, status, t;
	off_t end = 0;

	path_to(p, dir, "crossing");
	fd = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd, page, PAGE, 0, p);
	write_all(fd, page, PAGE, PAGE, p);
	CHECK(!fsync(fd), "fsync");
	m = map_shared(fd, 2 * PAGE);
	path_to(q, dir, "ballast");
	ballast = open_ok(q, O_CREAT | O_RDWR);
	while (pwrite(ballast, page, PAGE, end) == PAGE)
		end += PAGE;
	CHECK(errno == ENOSPC, "pwrite");
	for (step = 1; step <= 60; step++) {
		uint64_t v = 0x0101010101010101ULL * step;
		pid_t pid;

		end -= PAGE;
		CHECK(!ftruncate(ballast, end), "ftruncate");
		sync();
		pid = fork();
		CHECK(pid >= 0, "fork");
		if (!pid) {
			catch_bus();
			if (sigsetjmp(bus_jump, 0))
				_exit(1);
			bus_armed = 1;
			((volatile struct crossing_word *)(m + PAGE - 4))->v = v;
			_exit(0);
		}
		for (t = 0; waitpid(pid, &status, WNOHANG) != pid; t++) {
			if (t == 2000) {
				kill(pid, SIGKILL);
				fail("step %u: the store does not end", step);
			}
			usleep(10000);
		}
		CHECK(WIFEXITED(status) && WEXITSTATUS(status) < 2,
		      "status %#x", status);
		if (WEXITSTATUS(status)) {
			refused++;
			continue;
		}
		stored++;
		CHECK(!msync(m, 2 * PAGE, MS_SYNC), "msync");
		drop_caches();
		CHECK(pread(fd, got, 8, PAGE - 4) == 8 && !memcmp(got, &v, 8),
		      "step %u: data", step);
	}
	CHECK(stored && refused, "%u stored, %u refused", stored, refused);
	munmap(m, 2 * PAGE);
	close(fd);
	close(ballast);
	printf("CROSSING-OK stored=%u refused=%u\n", stored, refused);
}

/* --- freeze ---------------------------------------------------------- */

static void freeze(const char *dir, const char *dev)
{
	struct race *r = new_race();
	int dirfd = open_ok(dir, O_RDONLY | O_DIRECTORY);
	char p[PATH_MAX];
	uint64_t sum, stores;
	unsigned long written;
	int fd, i, round;

	path_to(p, dir, "frozen");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, R_MAP), "ftruncate");
	for (i = 0; i < 4; i++)
		if (!fork())
			race_storer(fd, r, i);
	/* Clean the pages again and again, so that stores fault all the time. */
	if (!fork()) {
		seed_rng(3);
		while (!r->stop) {
			if (!r->pause)
				fdatasync(fd);
			/* Or it would clean what a freeze has missed. */
			usleep(below(8000));
		}
		_exit(0);
	}
	for (round = 0; round < 90; round++) {
		/*
		 * Making room while a freeze waits must block neither of them:
		 * page faults find room at once, at the second try, or never.
		 */
		set_param("fail_charge", round % 3 == 0 ? "0" :
			  round % 3 == 1 ? "2" : "1");
		usleep(1000 + round * 300);
		CHECK(!ioctl(dirfd, FIFREEZE, 0), "FIFREEZE");
		written = vmstat("nr_written");
		r->pause = 1;
		/* No page may be dirty, none get dirty, none is written. */
		usleep(50000);
		CHECK(vmstat("nr_written") == written,
		      "round %d: pages were written while frozen", round);
		CHECK(!vmstat("nr_dirty") && !vmstat("nr_writeback"),
		      "round %d: %lu dirty pages while frozen", round,
		      vmstat("nr_dirty"));
		stores = r->stores;
		if (round % 15 == 0) {
			sum = device_sum(dev);
			sleep(1);
			CHECK(device_sum(dev) == sum,
			      "the device changed while frozen");
			CHECK(r->stores == stores, "stores while frozen");
		}
		CHECK(!ioctl(dirfd, FITHAW, 0), "FITHAW");
		r->pause = 0;
	}
	set_param("fail_charge", "0");
	stores = r->stores;
	usleep(100000);
	CHECK(r->stores > stores, "no store after the thaw");
	r->stop = 1;
	wait_children(5, "freeze");
	close(fd);
	close(dirfd);
	printf("FREEZE-OK stores=%llu\n", (unsigned long long)r->stores);
}

/* --- freeze-room ----------------------------------------------------- */

/*
 * Dirty pages of one file hold most of the space, far from a full volume. A
 * store into another file must write them back, also when it meets a freeze,
 * which holds s_umount until the page fault is over. No SIGBUS.
 */
static void freeze_room(const char *dir)
{
	int dirfd = open_ok(dir, O_RDONLY | O_DIRECTORY);
	static unsigned char buf[PAGE];
	char p[PATH_MAX], q[PATH_MAX];
	struct statvfs v;
	unsigned long pages, i;
	int fd, fd2, round, freezes = 0;

	put_file("/proc/sys/vm/dirty_writeback_centisecs", "0");
	put_file("/proc/sys/vm/dirty_background_ratio", "80");
	put_file("/proc/sys/vm/dirty_ratio", "90");
	path_to(p, dir, "holds");
	path_to(q, dir, "wants");
	fd = open_ok(p, O_CREAT | O_RDWR);
	fd2 = open_ok(q, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd2, 2000 * PAGE), "ftruncate");
	for (round = 0; round < 40; round++) {
		pid_t pid;
		int status;

		sync();
		CHECK(!statvfs(dir, &v), "statvfs");
		pages = (v.f_bavail - 300) / 3;
		for (i = 0; i < pages; i++)
			write_all(fd, buf, PAGE, i * PAGE, p);
		pid = fork();
		CHECK(pid >= 0, "fork");
		if (!pid) {
			unsigned char *m = map_shared(fd2, 2000 * PAGE);

			catch_bus();
			for (i = 0; i < 2000; i++)
				if (!try_store(m + i * PAGE, "s", 1))
					_exit(1);
			_exit(0);
		}
		while (waitpid(pid, &status, WNOHANG) != pid) {
			CHECK(!ioctl(dirfd, FIFREEZE, 0), "FIFREEZE");
			CHECK(!ioctl(dirfd, FITHAW, 0), "FITHAW");
			freezes++;
			usleep(500);
		}
		CHECK(WIFEXITED(status) && !WEXITSTATUS(status),
		      "round %d: a store with space got SIGBUS (%#x)", round,
		      status);
	}
	close(fd);
	close(fd2);
	close(dirfd);
	printf("FREEZE-ROOM-OK freezes=%d\n", freezes);
}

/* --- remount --------------------------------------------------------- */

#define RO_PAGES 512

static bool remount_ro(const char *dir)
{
	return !mount(NULL, dir, NULL, MS_REMOUNT | MS_RDONLY, NULL);
}

static bool is_ro(const char *dir)
{
	struct statvfs v;

	CHECK(!statvfs(dir, &v), "statvfs");
	return v.f_flag & ST_RDONLY;
}

/* Counts up in its own pages, until SIGBUS. */
static void ro_storer(int fd, volatile uint64_t *done, int id)
{
	uint64_t *m = (uint64_t *)map_shared(fd, RO_PAGES * PAGE);
	uint64_t n;

	catch_bus();
	for (n = 1;; n++) {
		unsigned int pg = (n * 37 % (RO_PAGES / 4)) * 4 + id;

		if (!try_store((unsigned char *)&m[pg * 512], &n, 8))
			_exit(0);
		done[pg] = n;
	}
}

static void remount(const char *dir)
{
	volatile uint64_t *done = mmap(NULL, RO_PAGES * 8,
				       PROT_READ | PROT_WRITE,
				       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	unsigned char *m;
	char p[PATH_MAX];
	int fd, i, out;

	CHECK(done != MAP_FAILED, "mmap");
	path_to(p, dir, "remount");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, RO_PAGES * PAGE), "ftruncate");
	/* A mapping that can write keeps the file system writable, closed file
	 * or not, and also if it is read-only for now. */
	m = map_shared(fd, PAGE);
	close(fd);
	CHECK(!remount_ro(dir) && errno == EBUSY, "remount with a mapping");
	strcpy((char *)m, "mapped");
	munmap(m, PAGE);
	fd = open_ok(p, O_RDWR);
	m = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
	CHECK(m != MAP_FAILED, "mmap");
	close(fd);
	CHECK(!remount_ro(dir) && errno == EBUSY, "remount, O_RDWR mapping");
	munmap(m, PAGE);
	CHECK(remount_ro(dir), "remount");
	CHECK(open(p, O_RDWR) < 0 && errno == EROFS, "open for writing");
	fd = open_ok(p, O_RDONLY);
	m = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
	CHECK(m != MAP_FAILED && !strcmp((char *)m, "mapped"), "data");
	munmap(m, PAGE);
	close(fd);
	CHECK(!mount(NULL, dir, NULL, MS_REMOUNT, NULL), "remount rw");

	/*
	 * The forced one does not ask. What was stored before SIGBUS is on the
	 * disk, all but the store that was under way in each process.
	 */
	fd = open_ok(p, O_RDWR);
	for (i = 0; i < 4; i++)
		if (!fork())
			ro_storer(fd, done, i);
	usleep(300000);
	out = open_ok("/proc/sysrq-trigger", O_WRONLY);
	CHECK(write(out, "u", 1) == 1, "sysrq-u");
	close(out);
	alarm(30);
	wait_children(4, "remount");
	alarm(0);
	/* SIGBUS comes at its start, before it has written everything. */
	for (i = 0; !is_ro(dir); i++) {
		CHECK(i < 300, "the volume does not get read-only");
		usleep(100000);
	}
	CHECK(open(p, O_RDWR) < 0 && errno == EROFS, "still writable");
	CHECK(!vmstat("nr_dirty"), "%lu dirty pages on a read-only volume",
	      vmstat("nr_dirty"));
	out = open_ok("/tmp/remount", O_CREAT | O_TRUNC | O_WRONLY);
	CHECK(write(out, (void *)done, RO_PAGES * 8) == RO_PAGES * 8, "save");
	close(out);
	printf("REMOUNT-OK\n");
}

static void remounted(const char *dir)
{
	uint64_t done[RO_PAGES], got, lost = 0, stored = 0;
	char p[PATH_MAX];
	int fd, i;

	fd = open_ok("/tmp/remount", O_RDONLY);
	CHECK(read(fd, done, sizeof(done)) == sizeof(done), "read");
	close(fd);
	path_to(p, dir, "remount");
	fd = open_ok(p, O_RDONLY);
	for (i = 0; i < RO_PAGES; i++) {
		CHECK(pread(fd, &got, 8, (off_t)i * PAGE) == 8, "read");
		stored += !!done[i];
		if (i && got < done[i])
			lost++;
	}
	CHECK(stored > RO_PAGES / 2, "%llu pages", (unsigned long long)stored);
	CHECK(lost <= 4, "%llu of %llu pages lost their last store",
	      (unsigned long long)lost, (unsigned long long)stored);
	printf("REMOUNTED-OK pages=%llu lost=%llu\n",
	       (unsigned long long)stored, (unsigned long long)lost);
}

/* --- pinned ---------------------------------------------------------- */

#define P_LEN	(4 << 20)

/*
 * O_DIRECT from another disk into the mapping: the pages stay pinned while the
 * disk writes into them, and writeback comes in between.
 */
static void pinned(const char *dir, const char *dev)
{
	unsigned char *m, *want;
	char p[PATH_MAX];
	int fd, disk, i, round;
	pid_t syncer;

	path_to(p, dir, "pinned");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, P_LEN), "ftruncate");
	disk = open_ok(dev, O_RDONLY | O_DIRECT);
	want = mmap(NULL, P_LEN, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(want != MAP_FAILED, "mmap");
	syncer = fork();
	if (!syncer)
		for (;;)
			fdatasync(fd);
	m = map_shared(fd, P_LEN);
	for (round = 0; round < 60; round++) {
		off_t at = (off_t)(round % 8) * P_LEN / 2;

		for (i = 0; i < P_LEN; i += P_LEN / 8)
			CHECK(pread(disk, m + i, P_LEN / 8, at + i) ==
			      P_LEN / 8, "O_DIRECT into the mapping");
		CHECK(pread(disk, want, P_LEN, at) == P_LEN, "O_DIRECT");
		CHECK(!memcmp(m, want, P_LEN), "round %d: the mapping", round);
		if (round % 5)
			continue;
		CHECK(!msync(m, P_LEN, MS_SYNC), "msync");
		munmap(m, P_LEN);
		drop_caches();
		m = map_shared(fd, P_LEN);
		CHECK(!memcmp(m, want, P_LEN), "round %d: the disk", round);
	}
	kill(syncer, SIGKILL);
	CHECK(waitpid(syncer, NULL, 0) == syncer, "wait");
	munmap(m, P_LEN);
	close(fd);
	close(disk);
	printf("PINNED-OK\n");
}

/*
 * A disk writes into the first page of each large folio, while writeback
 * cleans the folio and a write() to its second page makes it dirty again. The
 * kernel then does not mark it for the disk's page: it is dirty already.
 */
#define B_FOLIOS	64
#define B_FOLIO		65536

static void pinned_beside(const char *dir, const char *dev)
{
	const size_t len = B_FOLIOS * B_FOLIO;
	unsigned char *m, *want, *fill;
	struct iovec iov[B_FOLIOS];
	int fd, disk, i, round;
	unsigned int lost = 0;
	pid_t syncer, writer;
	char p[PATH_MAX];

	path_to(p, dir, "beside");
	fd = open_ok(p, O_CREAT | O_RDWR);
	disk = open_ok(dev, O_RDONLY | O_DIRECT);
	want = mmap(NULL, len, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	fill = mmap(NULL, len, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(want != MAP_FAILED && fill != MAP_FAILED, "mmap");
	memset(fill, 'f', len);
	CHECK(pwrite(fd, fill, len, 0) == (ssize_t)len, "write");
	syncer = fork();
	if (!syncer)
		for (;;)
			fdatasync(fd);
	writer = fork();
	if (!writer)
		for (i = 0;; i = (i + 1) % B_FOLIOS)
			if (pwrite(fd, fill, 4096,
				   (off_t)i * B_FOLIO + 4096) != 4096)
				_exit(1);
	for (round = 0; round < 400; round++) {
		off_t at = (off_t)(round % 100) * B_FOLIOS * 4096;

		/* Whole folios again, of 64 KiB. */
		if (!(round % 10)) {
			for (i = 0; i < B_FOLIOS; i++)
				CHECK(pwrite(fd, fill, B_FOLIO,
					     (off_t)i * B_FOLIO) == B_FOLIO,
				      "write a folio");
		}
		m = map_shared(fd, len);
		for (i = 0; i < B_FOLIOS; i++) {
			iov[i].iov_base = m + (size_t)i * B_FOLIO;
			iov[i].iov_len = 4096;
		}
		CHECK(preadv(disk, iov, B_FOLIOS, at) == B_FOLIOS * 4096,
		      "O_DIRECT into the mapping");
		CHECK(pread(disk, want, B_FOLIOS * 4096, at) ==
		      B_FOLIOS * 4096, "O_DIRECT");
		CHECK(!munmap(m, len) && !fsync(fd), "fsync");
		drop_caches();
		for (i = 0; i < B_FOLIOS; i++) {
			unsigned char page[4096];

			CHECK(pread(fd, page, 4096, (off_t)i * B_FOLIO) ==
			      4096, "read");
			lost += memcmp(page, want + (size_t)i * 4096, 4096) != 0;
		}
	}
	kill(syncer, SIGKILL);
	kill(writer, SIGKILL);
	CHECK(waitpid(syncer, NULL, 0) == syncer &&
	      waitpid(writer, NULL, 0) == writer, "wait");
	CHECK(!lost, "%u pages that the disk wrote are lost", lost);
	close(fd);
	close(disk);
	printf("BESIDE-OK\n");
}

/* --- deleted --------------------------------------------------------- */

static void deleted(const char *dir)
{
	size_t len = 4 << 20;
	unsigned char *buf = malloc(len), *m;
	struct statvfs v0, v1;
	char p[PATH_MAX];
	int fd, i;

	sync();
	CHECK(!statvfs(dir, &v0), "statvfs");
	path_to(p, dir, "deleted");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!ftruncate(fd, len), "ftruncate");
	m = map_shared(fd, len);
	pattern(m, len / 2, 6, 1, 0);
	CHECK(!unlink(p) && !close(fd), "unlink, close");
	pattern(m, len, 6, 2, 0);
	CHECK(!msync(m, len, MS_SYNC), "msync of a deleted file");
	drop_caches();
	CHECK(!madvise(m, len, MADV_DONTNEED), "madvise");
	drop_caches();
	CHECK(is_pattern(m, len, 6, 2, 0), "a deleted file lost its data");
	pattern(m, len, 6, 3, 0);	/* dirty at the end */
	CHECK(is_pattern(m, len, 6, 3, 0), "data");
	munmap(m, len);
	for (i = 0; i < 100; i++) {
		sync();
		CHECK(!statvfs(dir, &v1), "statvfs");
		if (v1.f_bfree >= v0.f_bfree)
			break;
		usleep(100000);
	}
	CHECK(v1.f_bfree >= v0.f_bfree, "%lu free blocks became %lu",
	      (unsigned long)v0.f_bfree, (unsigned long)v1.f_bfree);
	free(buf);
	printf("DELETED-OK\n");
}

/* --- abort ----------------------------------------------------------- */

static void abort_mapped(const char *dir)
{
	static unsigned char got[16 * PAGE];
	size_t len = 16 * PAGE;
	unsigned char *m, *ro;
	char p[PATH_MAX];
	int fd, fd2, i;

	catch_bus();
	path_to(p, dir, "mapped");
	fd = open_ok(p, O_CREAT | O_RDWR);
	fd2 = open_ok(p, O_RDWR);
	CHECK(!ftruncate(fd, len), "ftruncate");
	m = map_shared(fd, len);
	close(fd);
	pattern(m, len, 8, 1, 0);

	/* First an error that does not end the mount: msync tells, once. */
	set_param("fail_write_after", "1");
	CHECK(msync(m, len, MS_SYNC) && errno == EIO, "msync of failed data");
	set_param("fail_write_after", "0");
	CHECK(!msync(m, len, MS_SYNC), "msync tells twice");
	CHECK(fsync(fd2) && errno == EIO && !fsync(fd2),
	      "the other descriptor");
	pattern(m, len, 8, 1, 0);
	CHECK(!msync(m, len, MS_SYNC), "msync");

	/* Then a lost batch. */
	pattern(m, len / 2, 8, 2, 0);
	set_param("fail_flush_after", "1");
	CHECK(msync(m, len, MS_SYNC) && errno == EIO, "msync, lost batch");
	set_param("fail_flush_after", "0");
	for (i = 0; i < 3; i++)
		CHECK(msync(m, len, MS_SYNC) && errno == EIO &&
		      fsync(fd2) && errno == EIO, "every msync and fsync");
	CHECK(syncfs(fd2) && errno == EIO, "syncfs");
	CHECK(!try_store(m, "z", 1), "a store after the abort");
	CHECK(try_load(m), "a load after the abort");
	CHECK(mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd2, 0) ==
	      MAP_FAILED && (errno == EIO || errno == EROFS),
	      "a writable mapping after the abort");
	ro = mmap(NULL, len, PROT_READ, MAP_SHARED, fd2, 0);
	CHECK(ro != MAP_FAILED, "a read-only mapping after the abort");
	CHECK(mprotect(ro, len, PROT_READ | PROT_WRITE) && errno == EACCES,
	      "mprotect after the abort");
	munmap(ro, len);
	munmap(m, len);
	drop_caches();
	CHECK(read_all(fd2, got, len, 0, p) == len &&
	      is_pattern(got, len, 8, 1, 0), "the saved data");
	close(fd2);
	printf("ABORT-OK\n");
}

int main(int argc, char **argv)
{
	const char *cmd = argc > 2 ? argv[1] : "";
	const char *dir = argc > 2 ? argv[2] : "";

	setvbuf(stdout, NULL, _IOLBF, 0);
	if (!strcmp(cmd, "basic")) {
		catch_bus();
		basic(dir);
	} else if (!strcmp(cmd, "tail")) {
		tail(dir);
	} else if (!strcmp(cmd, "grow")) {
		grow(dir);
	} else if (!strcmp(cmd, "grow-hole")) {
		grow_hole(dir);
	} else if (!strcmp(cmd, "order")) {
		order(dir);
	} else if (!strcmp(cmd, "race") && argc == 4) {
		race(dir, atoi(argv[3]));
	} else if (!strcmp(cmd, "charge")) {
		charge(dir);
	} else if (!strcmp(cmd, "killed")) {
		killed(dir);
	} else if (!strcmp(cmd, "full")) {
		full(dir);
	} else if (!strcmp(cmd, "full-crossing")) {
		full_crossing(dir);
	} else if (!strcmp(cmd, "freeze") && argc == 4) {
		freeze(dir, argv[3]);
	} else if (!strcmp(cmd, "freeze-room")) {
		freeze_room(dir);
	} else if (!strcmp(cmd, "remount")) {
		remount(dir);
	} else if (!strcmp(cmd, "remounted")) {
		remounted(dir);
	} else if (!strcmp(cmd, "pinned") && argc == 4) {
		pinned(dir, argv[3]);
	} else if (!strcmp(cmd, "pinned-beside") && argc == 4) {
		pinned_beside(dir, argv[3]);
	} else if (!strcmp(cmd, "deleted")) {
		deleted(dir);
	} else if (!strcmp(cmd, "abort")) {
		abort_mapped(dir);
	} else {
		fail("usage: see the head of vm-rw-mmap.c");
	}
	return 0;
}
