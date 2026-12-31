/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static helper for the file-data tests of nxfs.ko (run-rw-data.sh,
 * run-rw-crash.sh, run-rw-mem.sh). It never mounts anything on its own; the
 * first command also runs on a FUSE mount on the host.
 *
 *   workload <dir> <seed> <ops>    random writes, truncates, renames and syncs
 *                                  against a copy in memory
 *   workload-compressed <dir> ...  the same, with every second file compressed
 *   semantics <dir>                what write(2) & Co. promise (needs root)
 *   concurrent <dir>               writers and readers of the same files
 *   capability <file>              a write removes security.capability
 *   fill-prepare <dir>             files for 'fill', before a snapshot
 *   fill <dir> <map> <writers>     fill the volume; record accepted bytes
 *   fill-verify <dir> <map>        check every byte of <map>
 *   freeze <dir> <dev>             a frozen file system does not write
 *   abort-data <dir> <mode>        lose a batch: write | flush | io | writeback
 *   given-up <dir>                 a mount after an internal error
 *   crash-write <dir> <seed>       print an ACK line for each durable change
 *   crash-verify <dir> <acks>      check a volume after a reset against them
 *   mem <dir> <MiB> <hog MiB>      write and check more than the memory holds
 */
#include "vm-common.h"
#include <linux/fiemap.h>
#include <linux/fs.h>

/* (<linux/fs.h> does not go with <sys/mount.h> everywhere.) */
#ifndef FS_IOC_GETFLAGS
#define FS_IOC_GETFLAGS		_IOR('f', 1, long)
#define FS_IOC_SETFLAGS		_IOW('f', 2, long)
#define FS_COMPR_FL		0x00000004
#define FS_IMMUTABLE_FL		0x00000010
#endif
#ifndef FS_IOC_FIEMAP
#define FS_IOC_FIEMAP _IOWR('f', 11, struct fiemap)
#endif

/* --- workload -------------------------------------------------------- */

#define W_FILES	14
#define W_MAX	(1600 * 1024)

struct wfile {
	unsigned char *data;
	size_t size;
	int fd;
	int name;	/* current name: files are renamed over each other */
};

static void w_verify(struct wfile *f, size_t off, size_t len, unsigned long op)
{
	static unsigned char buf[W_MAX + PAGE];
	size_t want = off >= f->size ? 0 :
		      len < f->size - off ? len : f->size - off;
	size_t got = read_all(f->fd, buf, len, off, "workload");
	size_t i;

	CHECK(got == want, "op %lu file %d: read %zu at %zu gave %zu, size %zu",
	      op, f->name, len, off, got, f->size);
	for (i = 0; i < got; i++)
		CHECK(buf[i] == f->data[off + i],
		      "op %lu file %d: byte %zu is %#x, not %#x (size %zu)", op,
		      f->name, off + i, buf[i], f->data[off + i], f->size);
}

/* `workload-compressed`: every second file is compressed. */
static bool some_compressed;

static void set_flags(int fd, unsigned int flags, const char *what)
{
	CHECK(!ioctl(fd, FS_IOC_SETFLAGS, &flags), "SETFLAGS %s", what);
}

static unsigned int get_flags(int fd, const char *what)
{
	unsigned int flags = ~0;

	CHECK(!ioctl(fd, FS_IOC_GETFLAGS, &flags), "GETFLAGS %s", what);
	return flags;
}

static void workload(const char *dir, uint64_t seed, unsigned long ops)
{
	struct wfile files[W_FILES];
	unsigned char *buf = malloc(W_MAX);
	struct timespec fixed[2] = { { 1700000000, 5 }, { 1700000001, 7 } };
	char p[PATH_MAX], q[PATH_MAX];
	int next_name = W_FILES;
	unsigned long op;
	int i;

	seed_rng(seed);
	for (i = 0; i < W_FILES; i++) {
		files[i].data = calloc(1, W_MAX);
		files[i].size = 0;
		files[i].name = i;
		path_to(p, dir, "w%d", i);
		files[i].fd = open_ok(p, O_CREAT | O_EXCL | O_RDWR);
		if (some_compressed && i % 2)
			set_flags(files[i].fd, FS_COMPR_FL, p);
	}
	for (op = 1; op <= ops; op++) {
		struct wfile *f = &files[below(W_FILES)];
		size_t off, len;

		/* Some files stay small, for inline data and its end. */
		size_t max = f - files < 5 ? 9000 : W_MAX;

		path_to(p, dir, "w%d", f->name);
		switch (below(24)) {
		case 0 ... 7:	/* write anywhere, any length */
			off = below(max - 1);
			len = 1 + below(below(4) ? 6000 : 200000);
			if (len > max - off)
				len = max - off;
write_it:
			if (below(some_compressed ? 2 : 4))
				pattern(buf, len, seed, op, off);
			else
				memset(buf, (int)op, len);	/* compressible */
			write_all(f->fd, buf, len, off, "workload");
			if (off > f->size)
				memset(f->data + f->size, 0, off - f->size);
			memcpy(f->data + off, buf, len);
			if (off + len > f->size)
				f->size = off + len;
			break;
		case 8 ... 10:	/* append */
			off = f->size;
			len = 1 + below(5000);
			if (len > max - off)
				break;
			goto write_it;
		case 11:	/* whole pages */
			off = below(max / PAGE) * PAGE;
			len = (1 + below(20)) * PAGE;
			if (len > max - off)
				len = max - off;
			if (!len)
				break;
			goto write_it;
		case 12:
		case 13:	/* shrink */
			len = below(f->size + 1);
			CHECK(!ftruncate(f->fd, len), "ftruncate %s", p);
			f->size = len;
			break;
		case 14:	/* grow or shrink */
			len = below(max);
			CHECK(!truncate(p, len), "truncate %s", p);
			if (len > f->size)
				memset(f->data + f->size, 0, len - f->size);
			f->size = len;
			break;
		case 15:
			CHECK(!fsync(f->fd), "fsync %s", p);
			break;
		case 16:
			CHECK(!fdatasync(f->fd), "fdatasync %s", p);
			break;
		case 17:
			if (!below(6))
				sync();
			if (!below(3))
				drop_caches();
			break;
		case 18:	/* a new descriptor, maybe O_APPEND or O_TRUNC */
			close(f->fd);
			if (!below(5)) {
				f->fd = open_ok(p, O_RDWR | O_TRUNC);
				f->size = 0;
			} else {
				f->fd = open_ok(p, O_RDWR);
			}
			break;
		case 19: {	/* save by rename */
			int fd;

			len = 1 + below(max);
			pattern(buf, len, seed, op, 0);
			path_to(q, dir, "w%d", next_name++);
			fd = open_ok(q, O_CREAT | O_EXCL | O_RDWR);
			if (some_compressed && next_name % 2)
				set_flags(fd, FS_COMPR_FL, q);
			write_all(fd, buf, len, 0, "workload");
			CHECK(!rename(q, p), "rename %s %s", q, p);
			/* The old file lives on in its descriptor. */
			w_verify(f, 0, W_MAX, op);
			close(f->fd);
			f->fd = fd;
			memcpy(f->data, buf, len);
			f->size = len;
			break;
		}
		default:
			off = below(max);
			w_verify(f, off, 1 + below(100000), op);
		}
		CHECK(size_of(p) == (off_t)f->size, "op %lu: size of %s", op, p);
	}
	for (i = 0; i < W_FILES; i++)
		w_verify(&files[i], 0, W_MAX, ops);
	sync();
	drop_caches();
	for (i = 0; i < W_FILES; i++) {
		w_verify(&files[i], 0, W_MAX, ops);
		CHECK(!futimens(files[i].fd, fixed), "futimens");
		CHECK(!close(files[i].fd), "close");
	}
	printf("WORKLOAD-OK ops=%lu\n", ops);
}

/* --- semantics ------------------------------------------------------- */

static int64_t ns(struct timespec t)
{
	return t.tv_sec * 1000000000LL + t.tv_nsec;
}

/* Run @fn as an ordinary user in a child. */
static void as_user(void (*fn)(const char *), const char *arg)
{
	pid_t pid = fork();

	CHECK(pid >= 0, "fork");
	if (!pid) {
		CHECK(!setgid(1000) && !setuid(1000), "setuid");
		fn(arg);
		_exit(0);
	}
	wait_children(1, "as_user");
}

static void append_one(const char *path)
{
	int fd = open_ok(path, O_WRONLY | O_APPEND);

	CHECK(write(fd, "x", 1) == 1, "write %s", path);
	close(fd);
}

static void truncate_one(const char *path)
{
	CHECK(!truncate(path, 1), "truncate %s", path);
}

/* FIEMAP of the whole file into `m`, with room for `room` extents. */
static void fiemap_ok(int fd, struct fiemap *m, unsigned int room)
{
	memset(m, 0, sizeof(*m));
	m->fm_length = FIEMAP_MAX_OFFSET;
	m->fm_extent_count = room;
	CHECK(!ioctl(fd, FS_IOC_FIEMAP, m), "FIEMAP");
}

static void where_it_is(const char *dir)
{
	static uint64_t space[1024];
	static unsigned char buf[4 * PAGE];
	struct fiemap *m = (struct fiemap *)space;
	struct fiemap_extent *e = m->fm_extents;
	char p[PATH_MAX];
	uint64_t was;
	int fd;

	path_to(p, dir, "where");
	fd = open_ok(p, O_CREAT | O_RDWR);
	fiemap_ok(fd, m, 8);
	CHECK(m->fm_mapped_extents == 0, "an empty file has a place");

	memset(buf, 0x3c, sizeof(buf));
	write_all(fd, buf, 3 * PAGE, PAGE, "where");
	write_all(fd, buf, 100, 20 * PAGE, "where");
	/* What is only in memory has no place: the call writes it. */
	fiemap_ok(fd, m, 0);
	CHECK(m->fm_mapped_extents == 2, "%u extents", m->fm_mapped_extents);
	fiemap_ok(fd, m, 8);
	CHECK(m->fm_mapped_extents == 2, "%u extents", m->fm_mapped_extents);
	CHECK(e[0].fe_logical == PAGE && e[0].fe_length == 3 * PAGE &&
	      e[0].fe_physical && !(e[0].fe_physical % PAGE) && !e[0].fe_flags,
	      "first extent: at %llu, %llu bytes, flags %x",
	      (unsigned long long)e[0].fe_logical,
	      (unsigned long long)e[0].fe_length, e[0].fe_flags);
	CHECK(e[1].fe_logical == 20 * PAGE && e[1].fe_length == PAGE &&
	      e[1].fe_flags == FIEMAP_EXTENT_LAST, "last extent: flags %x",
	      e[1].fe_flags);
	was = e[0].fe_physical;
	/* No room for all: the last one is not marked. */
	fiemap_ok(fd, m, 1);
	CHECK(m->fm_mapped_extents == 1 && !e[0].fe_flags &&
	      e[0].fe_physical == was, "one extent: flags %x", e[0].fe_flags);
	/* A part of the file. */
	memset(m, 0, sizeof(*m));
	m->fm_start = 2 * PAGE;
	m->fm_length = PAGE;
	m->fm_extent_count = 8;
	CHECK(!ioctl(fd, FS_IOC_FIEMAP, m) && m->fm_mapped_extents == 1 &&
	      e[0].fe_logical <= 2 * PAGE &&
	      e[0].fe_logical + e[0].fe_length >= 3 * PAGE &&
	      e[0].fe_physical - e[0].fe_logical == was - PAGE,
	      "FIEMAP of one page");

	CHECK(!fallocate(fd, 0, 30 * PAGE, 4 * PAGE), "fallocate");
	fiemap_ok(fd, m, 8);
	CHECK(m->fm_mapped_extents == 3 && e[2].fe_flags ==
	      (FIEMAP_EXTENT_UNWRITTEN | FIEMAP_EXTENT_LAST),
	      "preallocated: %u extents, flags %x", m->fm_mapped_extents,
	      e[2].fe_flags);
	close(fd);
}

static void compress_flag(const char *dir)
{
	const size_t len = 512 * PAGE;
	unsigned char *buf = malloc(len), *got = malloc(len);
	unsigned int flags = FS_IMMUTABLE_FL;
	struct statvfs v0, v1;
	struct stat a, b;
	char p[PATH_MAX];
	int fd, dfd;

	CHECK(buf && got, "malloc");
	path_to(p, dir, "chattr");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!get_flags(fd, "of a new file"), "a new file has flags");
	CHECK(!fstat(fd, &a), "fstat");
	usleep(30000);
	set_flags(fd, FS_COMPR_FL, "+c");
	CHECK(get_flags(fd, "+c") == FS_COMPR_FL, "+c is not there");
	CHECK(!fstat(fd, &b) && ns(b.st_ctim) > ns(a.st_ctim) &&
	      ns(b.st_mtim) == ns(a.st_mtim), "times after +c");
	/* No other flag, and a refused call changes nothing. */
	CHECK(ioctl(fd, FS_IOC_SETFLAGS, &flags) < 0 && errno == EOPNOTSUPP,
	      "+i: errno %d", errno);
	CHECK(get_flags(fd, "after +i") == FS_COMPR_FL, "+i dropped +c");
	dfd = open_ok(dir, O_RDONLY | O_DIRECTORY);
	flags = FS_COMPR_FL;
	CHECK(!get_flags(dfd, "of a directory"), "a directory has flags");
	CHECK(ioctl(dfd, FS_IOC_SETFLAGS, &flags) < 0 && errno == EOPNOTSUPP,
	      "+c of a directory: errno %d", errno);
	close(dfd);

	memset(buf, 0x5c, len);
	pattern(buf, 20 * PAGE, 13, 1, 0);
	sync();
	CHECK(!statvfs(dir, &v0), "statvfs");
	write_all(fd, buf, len, 0, p);
	sync();
	CHECK(!statvfs(dir, &v1), "statvfs");
	CHECK(v1.f_bfree + 200 > v0.f_bfree, "a compressed file took %lld blocks",
	      (long long)v0.f_bfree - (long long)v1.f_bfree);
	/* What is there stays as it is; new data is stored plain. */
	set_flags(fd, 0, "-c");
	CHECK(!get_flags(fd, "-c"), "-c is still there");
	memset(buf + 100 * PAGE, 0x77, 7 * PAGE + 5);
	write_all(fd, buf + 100 * PAGE, 7 * PAGE + 5, 100 * PAGE, p);
	drop_caches();
	CHECK(read_all(fd, got, len, 0, p) == len && !memcmp(got, buf, len),
	      "data of a file that was compressed");
	close(fd);
	free(buf);
	free(got);
}

static void semantics(const char *dir)
{
	static unsigned char buf[64 * PAGE], got[64 * PAGE];
	char p[PATH_MAX], q[PATH_MAX];
	struct stat a, b;
	struct statvfs v0, v1;
	struct timespec pause = { 0, 30 * 1000 * 1000 };
	unsigned char *map;
	off_t off;
	int fd, fd2, i;
	loff_t from, to;

	umask(0);
	pattern(buf, sizeof(buf), 1, 1, 0);

	/* The rest of the last page is zero whatever was there before. */
	path_to(p, dir, "eof");
	fd = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd, buf, 3000, 0, "eof");
	CHECK(!ftruncate(fd, 1000), "ftruncate");
	CHECK(!ftruncate(fd, 6000), "ftruncate");
	for (i = 0; i < 2; i++) {
		CHECK(read_all(fd, got, 8192, 0, "eof") == 6000, "size");
		CHECK(!memcmp(got, buf, 1000), "eof: data");
		for (off = 1000; off < 6000; off++)
			CHECK(!got[off], "eof: byte %lld, pass %d",
			      (long long)off, i);
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	/* A write behind the end leaves a hole that reads as zeros. */
	write_all(fd, buf, 10, 30000, "eof");
	CHECK(read_all(fd, got, sizeof(got), 0, "eof") == 30010, "size");
	for (off = 1000; off < 30000; off++)
		CHECK(!got[off], "hole: byte %lld", (long long)off);
	close(fd);

	/* O_DIRECT, at any place and of any length, beside normal calls. */
	path_to(p, dir, "direct");
	fd = open_ok(p, O_CREAT | O_RDWR | O_DIRECT);
	fd2 = open_ok(p, O_RDWR);
	write_all(fd, buf, 5000, 7, "direct");
	write_all(fd2, buf + 9000, 100, 2000, "beside direct");
	write_all(fd, buf, 2 * PAGE, 4 * PAGE, "direct, whole pages");
	for (i = 0; i < 2; i++) {
		CHECK(read_all(fd, got, sizeof(got), 0, "direct") == 6 * PAGE,
		      "size");
		CHECK(!memcmp(got + 7, buf, 1993), "direct: before");
		CHECK(!memcmp(got + 2000, buf + 9000, 100), "direct: beside");
		CHECK(!memcmp(got + 2100, buf + 2093, 2907), "direct: after");
		CHECK(!memcmp(got + 4 * PAGE, buf, 2 * PAGE), "direct: pages");
		CHECK(read_all(fd2, got, 100, 4 * PAGE, "normal") == 100 &&
		      !memcmp(got, buf, 100), "a normal read of it");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	close(fd);
	close(fd2);

	where_it_is(dir);
	compress_flag(dir);

	/* O_APPEND goes to the end that another descriptor made. */
	path_to(p, dir, "append");
	fd = open_ok(p, O_CREAT | O_RDWR | O_APPEND);
	fd2 = open_ok(p, O_RDWR);
	CHECK(write(fd, "one", 3) == 3, "append");
	CHECK(pwrite(fd2, "TWO", 3, 3) == 3, "pwrite");
	CHECK(write(fd, "three", 5) == 5, "append");
	CHECK(read_all(fd2, got, 100, 0, "append") == 11, "append size");
	CHECK(!memcmp(got, "oneTWOthree", 11), "append data");
	close(fd);
	close(fd2);

	/* O_SYNC and O_DSYNC (what they promise is in run-rw-crash.sh). */
	path_to(p, dir, "osync");
	fd = open_ok(p, O_CREAT | O_RDWR | O_SYNC);
	CHECK(write(fd, buf, 5000) == 5000, "O_SYNC");
	close(fd);
	fd = open_ok(p, O_RDWR | O_DSYNC);
	CHECK(pwrite(fd, buf, 5000, 5000) == 5000, "O_DSYNC");
	close(fd);

	/* Only root keeps set-id bits when it writes. */
	path_to(p, dir, "suid");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!fchown(fd, 1000, 1000) && !fchmod(fd, 06777), "chmod");
	append_one(p);
	CHECK(!fstat(fd, &a) && (a.st_mode & 07777) == 06777,
	      "root's write changed the mode to %o", a.st_mode);
	as_user(append_one, p);
	CHECK(!fstat(fd, &a) && (a.st_mode & 07777) == 0777,
	      "set-id bits after a write: %o", a.st_mode);
	CHECK(!fchmod(fd, 06777), "chmod");
	as_user(truncate_one, p);
	CHECK(!fstat(fd, &a) && (a.st_mode & 07777) == 0777 && a.st_size == 1,
	      "set-id bits after a truncate: %o", a.st_mode);
	close(fd);

	/* Times: a write moves mtime and ctime, not atime. */
	path_to(p, dir, "times");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!fstat(fd, &a), "stat");
	nanosleep(&pause, NULL);
	CHECK(write(fd, buf, 100) == 100 && !fstat(fd, &b), "write");
	CHECK(ns(b.st_mtim) > ns(a.st_mtim) && ns(b.st_ctim) > ns(a.st_ctim) &&
	      ns(b.st_atim) == ns(a.st_atim), "times after a write");
	CHECK(!fsync(fd) && !fstat(fd, &a), "fsync");
	CHECK(ns(b.st_mtim) == ns(a.st_mtim) && ns(b.st_ctim) == ns(a.st_ctim),
	      "times after fsync");
	/* relatime: the first read after a change moves atime, no other. */
	nanosleep(&pause, NULL);
	CHECK(pread(fd, got, 10, 0) == 10 && !fstat(fd, &b), "read");
	CHECK(ns(b.st_atim) > ns(a.st_atim) && ns(b.st_mtim) == ns(a.st_mtim) &&
	      ns(b.st_ctim) == ns(a.st_ctim), "times after a read");
	nanosleep(&pause, NULL);
	CHECK(pread(fd, got, 10, 0) == 10 && !fstat(fd, &a), "read");
	CHECK(ns(b.st_atim) == ns(a.st_atim), "atime after a second read");
	/* truncate(2) to the same size changes no time, ftruncate(2) does. */
	nanosleep(&pause, NULL);
	CHECK(!truncate(p, 100) && !fstat(fd, &b), "truncate");
	CHECK(ns(b.st_mtim) == ns(a.st_mtim), "mtime after an empty truncate");
	CHECK(!ftruncate(fd, 100) && !fstat(fd, &b), "ftruncate");
	CHECK(ns(b.st_mtim) > ns(a.st_mtim), "mtime after ftruncate");
	nanosleep(&pause, NULL);
	CHECK(!truncate(p, 50) && !fstat(fd, &a), "truncate");
	CHECK(ns(a.st_mtim) > ns(b.st_mtim), "mtime after a truncate");
	{
		/* Set times survive writeback of older data. */
		struct timespec set[2] = { { 1111, 1 }, { 2222, 2 } };

		CHECK(write(fd, buf, 9000) == 9000, "write");
		CHECK(!futimens(fd, set), "futimens");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
		CHECK(!fstat(fd, &a) && ns(a.st_atim) == ns(set[0]) &&
		      ns(a.st_mtim) == ns(set[1]), "set times were lost");
	}
	/* A link, a chmod and a rename while data is dirty keep the size. */
	path_to(q, dir, "times2");
	CHECK(write(fd, buf, 50000) == 50000, "write");
	CHECK(!link(p, q) && !chmod(p, 0604) && !unlink(p) && !rename(q, p),
	      "link, chmod, unlink, rename");
	CHECK(!fstat(fd, &a) && a.st_size == 59100 && a.st_nlink == 1 &&
	      (a.st_mode & 07777) == 0604, "size %lld nlink %d mode %o",
	      (long long)a.st_size, (int)a.st_nlink, a.st_mode);
	close(fd);

	/* Blocks and free space count dirty pages. */
	path_to(p, dir, "blocks");
	sync();
	CHECK(!statvfs(dir, &v0), "statvfs");
	fd = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd, buf, sizeof(buf), 0, "blocks");
	CHECK(!fstat(fd, &a) && a.st_blocks == sizeof(buf) / 512,
	      "%lld blocks while dirty", (long long)a.st_blocks);
	CHECK(!statvfs(dir, &v1), "statvfs");
	CHECK(v0.f_bfree - v1.f_bfree >= 64 && v0.f_bfree - v1.f_bfree < 100,
	      "free blocks went from %lu to %lu", (unsigned long)v0.f_bfree,
	      (unsigned long)v1.f_bfree);
	CHECK(!fsync(fd) && !fstat(fd, &a) &&
	      a.st_blocks == sizeof(buf) / 512, "%lld blocks when written",
	      (long long)a.st_blocks);
	CHECK(!ftruncate(fd, PAGE + 1) && !fstat(fd, &a) && a.st_blocks == 16,
	      "%lld blocks after a truncate", (long long)a.st_blocks);
	close(fd);

	/* Still refused. */
	fd = open_ok(p, O_RDWR);
	write_all(fd, buf, 3 * PAGE, 0, "mmap");
	CHECK(fallocate(fd, FALLOC_FL_COLLAPSE_RANGE, 0, PAGE) < 0 &&
	      errno == EOPNOTSUPP, "fallocate");
	CHECK(swapon(p, 0) < 0 && errno == EINVAL, "swapon");
	close(fd);
	fd2 = open_ok(p, O_RDONLY);
	fd = open_ok(p, O_RDWR);
	/* A shared read-only mapping follows writes; it stays read-only. */
	map = mmap(NULL, 3 * PAGE, PROT_READ, MAP_SHARED, fd2, 0);
	CHECK(map != MAP_FAILED, "shared read-only mmap");
	CHECK(!memcmp(map, buf, 3 * PAGE), "mmap: data");
	write_all(fd, "changed", 7, PAGE, "mmap");
	CHECK(!memcmp(map + PAGE, "changed", 7), "mmap does not see a write");
	CHECK(mprotect(map, PAGE, PROT_READ | PROT_WRITE) < 0 &&
	      errno == EACCES, "mprotect made a shared mapping writable");
	munmap(map, 3 * PAGE);
	close(fd2);
	/* A private one can be written; the file does not change. */
	map = mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	CHECK(map != MAP_FAILED, "private mmap");
	memset(map, 'P', 100);
	CHECK(pread(fd, got, 100, 0) == 100 && !memcmp(got, buf, 100),
	      "a private write reached the file");
	/* Past the end after a truncate: SIGBUS, not stale data. */
	CHECK(!ftruncate(fd, PAGE), "ftruncate");
	{
		pid_t pid = fork();
		int status;

		CHECK(pid >= 0, "fork");
		if (!pid) {
			volatile unsigned char c = map[2 * PAGE];

			_exit(c ? 1 : 2);
		}
		CHECK(waitpid(pid, &status, 0) == pid && WIFSIGNALED(status) &&
		      WTERMSIG(status) == SIGBUS, "mmap past the end: %#x",
		      status);
	}
	munmap(map, 3 * PAGE);
	close(fd);

	/* A deleted file goes on. */
	path_to(p, dir, "deleted");
	fd = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd, buf, 20000, 0, "deleted");
	CHECK(!unlink(p), "unlink");
	write_all(fd, buf + 20000, 20000, 20000, "deleted");
	CHECK(!fsync(fd), "fsync of a deleted file");
	drop_caches();
	CHECK(!ftruncate(fd, 35000), "ftruncate");
	CHECK(read_all(fd, got, sizeof(got), 0, "deleted") == 35000 &&
	      !memcmp(got, buf, 35000), "deleted: data");
	write_all(fd, buf, 1000, 0, "deleted");	/* dirty at the last close */
	close(fd);

	/* sendfile, splice and copy_file_range into a file. */
	path_to(p, dir, "blocks");
	fd = open_ok(p, O_RDWR | O_TRUNC);
	write_all(fd, buf, sizeof(buf), 0, "copy");
	path_to(q, dir, "copied");
	fd2 = open_ok(q, O_CREAT | O_RDWR);
	off = 0;
	while (off < 100000)
		CHECK(sendfile(fd2, fd, &off, 100000 - off) > 0, "sendfile");
	from = to = 100000;
	while (from < (loff_t)sizeof(buf))
		CHECK(copy_file_range(fd, &from, fd2, &to, sizeof(buf) - from,
				      0) > 0, "copy_file_range");
	CHECK(read_all(fd2, got, sizeof(got), 0, "copy") == sizeof(buf) &&
	      !memcmp(got, buf, sizeof(buf)), "copied data");
	close(fd);
	close(fd2);

	/* Writes of a buffer that is not there: an error, nothing torn. */
	map = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
		   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(map != MAP_FAILED && !munmap(map + PAGE, PAGE), "mmap");
	memset(map, 'q', PAGE);
	path_to(p, dir, "fault");
	fd = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd, buf, 3 * PAGE, 0, "fault");
	CHECK(!fsync(fd), "fsync");
	drop_caches();
	CHECK(pwrite(fd, map + PAGE, 100, 50) == -1 && errno == EFAULT,
	      "a write from nowhere");
	i = pwrite(fd, map + PAGE - 100, 200, 5000);
	CHECK(i >= 0 && i <= 100, "half a write gave %d", i);
	memcpy(buf + 5000, map, i);
	CHECK(!fsync(fd), "fsync");
	drop_caches();
	CHECK(read_all(fd, got, 3 * PAGE, 0, "fault") == 3 * PAGE &&
	      !memcmp(got, buf, 3 * PAGE), "data after a bad write");
	CHECK(pwrite(fd, map + PAGE, 100, 90000) == -1 && errno == EFAULT &&
	      size_of(p) == 3 * PAGE, "a bad write changed the size");
	close(fd);

	/* Sparse, far out. */
	path_to(p, dir, "far");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(pwrite(fd, "end", 3, 1LL << 40) == 3, "far write");
	CHECK(!fsync(fd) && size_of(p) == (1LL << 40) + 3, "far size");
	CHECK(pread(fd, got, 3, 1LL << 40) == 3 && !memcmp(got, "end", 3),
	      "far data");
	CHECK(!ftruncate(fd, 0), "far truncate");
	close(fd);
	printf("SEMANTICS-OK\n");
}

static void capability(const char *path)
{
	unsigned char v[64];
	struct stat st;

	CHECK(getxattr(path, "security.capability", v, sizeof(v)) > 0,
	      "%s has no capability", path);
	CHECK(setxattr(path, "user.x", "v", 1, 0) == 0, "setxattr");
	CHECK(getxattr(path, "security.capability", v, sizeof(v)) > 0,
	      "%s has lost the capability", path);
	append_one(path);
	CHECK(getxattr(path, "security.capability", v, sizeof(v)) < 0 &&
	      errno == ENODATA, "the capability survived a write");
	CHECK(getxattr(path, "user.keep", v, sizeof(v)) == 4,
	      "another attribute was lost");
	CHECK(!stat(path, &st), "stat");
	printf("CAPABILITY-OK\n");
}

/* --- concurrent ------------------------------------------------------ */

#define C_PAGES	256
#define C_PROCS	6

/* Page @page of @fd is empty, or one pattern of (writer, round). */
static int whole_page(int fd, uint64_t page)
{
	unsigned char buf[PAGE];
	uint64_t head[2];
	ssize_t n = pread(fd, buf, PAGE, page * PAGE);

	CHECK(n == 0 || n == PAGE, "shared: read gave %zd", n);
	memcpy(head, buf, sizeof(head));
	if (!n)
		return 1;
	if (!head[0] && !head[1]) {	/* a hole: zeros only */
		for (n = 0; n < PAGE; n++)
			if (buf[n])
				return 0;
		return 1;
	}
	return head[0] < 3 && is_pattern(buf + 16, PAGE - 16, head[0], head[1],
					 page * PAGE + 16);
}

/*
 * Every process writes whole pages into the same file, in random places, while
 * others read them, truncate and extend a second file, and drop the caches. A
 * read may see a page that is being overwritten half old and half new, as on
 * ext4 (reads take no lock); a moment later the page must be whole, and in the
 * end every page must be, in the cache and on the disk.
 */
static void concurrent(const char *dir)
{
	unsigned char buf[PAGE];
	char p[PATH_MAX], q[PATH_MAX];
	int proc, fd, fd2;

	path_to(p, dir, "shared");
	path_to(q, dir, "resized");
	close(open_ok(p, O_CREAT | O_RDWR));
	close(open_ok(q, O_CREAT | O_RDWR));
	for (proc = 0; proc < C_PROCS; proc++) {
		pid_t pid = fork();
		int round;

		CHECK(pid >= 0, "fork");
		if (pid)
			continue;
		seed_rng(100 + proc);
		fd = open_ok(p, O_RDWR);
		fd2 = open_ok(q, O_RDWR);
		for (round = 1; round <= 4000; round++) {
			uint64_t page = below(C_PAGES), head[2];
			ssize_t n;

			if (proc < 3) {
				head[0] = proc;
				head[1] = round;
				pattern(buf, PAGE, proc, round, page * PAGE);
				memcpy(buf, head, sizeof(head));
				write_all(fd, buf, PAGE, page * PAGE, "shared");
				if (!below(200))
					CHECK(!fsync(fd), "fsync");
				if (!below(20))
					CHECK(!ftruncate(fd2, below(400000)),
					      "ftruncate");
				else
					write_all(fd2, "\377\377", 2,
						  below(400000), "resized");
				continue;
			}
			for (n = 0; !whole_page(fd, page); n++) {
				CHECK(n < 100, "shared: page %llu stays torn",
				      (unsigned long long)page);
				usleep(1000);
			}
			n = pread(fd2, buf, PAGE, below(400000));
			CHECK(n >= 0, "resized: read");
			while (n--)
				CHECK(!buf[n] || buf[n] == 0377,
				      "resized: byte %#x", buf[n]);
			if (proc == 3 && !below(100))
				drop_caches();
			if (proc == 4 && !below(300))
				sync();
		}
		_exit(0);
	}
	wait_children(C_PROCS, "concurrent");
	fd = open_ok(p, O_RDWR);
	for (proc = 0; proc < 2; proc++) {
		uint64_t page;

		for (page = 0; page < C_PAGES; page++)
			CHECK(whole_page(fd, page), "shared: page %llu is torn %s",
			      (unsigned long long)page,
			      proc ? "on the disk" : "in the cache");
		CHECK(!fsync(fd), "fsync");
		drop_caches();
	}
	close(fd);
	printf("CONCURRENT-OK\n");
}

/* --- fill ------------------------------------------------------------ */

/*
 * What the writers were told is written, in shared memory and later in <map>:
 * for each file one version per page and the size.
 */
#define F_OLD_PAGES	2048	/* old/big: 8 MiB, held by a snapshot */
#define F_SMALL		400	/* old/s*: 5000 bytes each, too */
#define F_NEW_PAGES	8192
#define F_WRITERS	8
#define F_NEWSMALL	4000

struct fill_map {
	uint32_t writers;
	uint32_t enospc;
	uint32_t old_ver[F_OLD_PAGES];
	uint32_t small_ver[F_SMALL];
	struct {
		uint64_t size;
		uint32_t made;
		uint16_t small[F_NEWSMALL];	/* size of n<w>/f<i>, 0: none */
	} w[F_WRITERS];
};

#define KEY_OLD		1000000ULL
#define KEY_SMALL	2000000ULL
#define KEY_BIG		3000000ULL
#define KEY_NEW		4000000ULL

static void fill_writer(const char *dir, struct fill_map *m, int w)
{
	unsigned char buf[16 * PAGE];
	char p[PATH_MAX];
	int big, old, full = 0;
	uint32_t round;

	seed_rng(7000 + w);
	path_to(p, dir, "n%d", w);
	/* Like any other change, this can fail on a full volume. */
	if (mkdir(p, 0755))
		_exit(errno == ENOSPC ? 0 : 1);
	path_to(p, dir, "n%d/big", w);
	big = open(p, O_CREAT | O_RDWR, 0644);
	if (big < 0)
		_exit(errno == ENOSPC ? 0 : 1);
	path_to(p, dir, "old/big");
	old = open_ok(p, O_RDWR);

	for (round = 1; full < 40; round++) {
		ssize_t n;
		size_t len;

		switch (below(4)) {
		case 0:	{	/* append to a large file */
			off_t at = m->w[w].size;

			len = 1 + below(sizeof(buf));
			if (at + len > F_NEW_PAGES * PAGE)
				break;
			pattern(buf, len, KEY_BIG + w, 1, at);
			n = pwrite(big, buf, len, at);
			CHECK(n > 0 || errno == ENOSPC, "append: %zd", n);
			full += n < (ssize_t)len;
			if (n > 0)
				m->w[w].size += n;
			break;
		}
		case 1: {	/* overwrite a page the snapshot shares */
			unsigned int pg = below(F_OLD_PAGES / m->writers) *
					  m->writers + w;

			pattern(buf, PAGE, KEY_OLD + pg, round, 0);
			n = pwrite(old, buf, PAGE, (off_t)pg * PAGE);
			CHECK(n == PAGE || (n < 0 && errno == ENOSPC),
			      "overwrite: %zd", n);
			if (n == PAGE)
				m->old_ver[pg] = round;
			else
				full++;
			break;
		}
		case 2: {	/* rewrite a small old file in place */
			unsigned int f = below(F_SMALL / m->writers) *
					 m->writers + w;
			int fd;

			path_to(p, dir, "old/s%u", f);
			fd = open_ok(p, O_RDWR);
			pattern(buf, 5000, KEY_SMALL + f, round, 0);
			n = pwrite(fd, buf, PAGE, 0);
			CHECK(n == PAGE || (n < 0 && errno == ENOSPC),
			      "small: %zd", n);
			if (n == PAGE)
				m->small_ver[f] = round;
			else
				full++;
			CHECK(!close(fd), "close");
			break;
		}
		default: {	/* a new small file, often inline */
			uint32_t i = m->w[w].made;
			int fd;

			if (i == F_NEWSMALL)
				break;
			path_to(p, dir, "n%d/f%u", w, i);
			fd = open(p, O_CREAT | O_EXCL | O_RDWR, 0644);
			if (fd < 0) {
				CHECK(errno == ENOSPC, "create %s", p);
				full++;
				break;
			}
			len = 1 + below(below(2) ? 1900 : 9000);
			pattern(buf, len, KEY_NEW + w * F_NEWSMALL + i, 1, 0);
			n = pwrite(fd, buf, len, 0);
			CHECK(n > 0 || errno == ENOSPC, "new: %zd", n);
			full += n < (ssize_t)len;
			m->w[w].small[i] = n > 0 ? n : 0;
			m->w[w].made++;
			CHECK(!close(fd), "close");
			break;
		}
		}
		if (!below(1500))
			sync();
	}
	__atomic_fetch_add(&m->enospc, full, __ATOMIC_RELAXED);
	/* No accepted page may fail now for lack of space. */
	CHECK(!fsync(big), "fsync of the large file");
	CHECK(!fsync(old), "fsync of the old file");
	CHECK(!syncfs(big), "syncfs");
	_exit(0);
}

static void fill(const char *dir, const char *map, int writers)
{
	struct fill_map *m = mmap(NULL, sizeof(*m), PROT_READ | PROT_WRITE,
				  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	struct statvfs v;
	int w, fd;

	CHECK(m != MAP_FAILED, "mmap");
	m->writers = writers;
	for (w = 0; w < writers; w++) {
		pid_t pid = fork();

		CHECK(pid >= 0, "fork");
		if (!pid)
			fill_writer(dir, m, w);
	}
	wait_children(writers, "fill");
	CHECK(!statvfs(dir, &v), "statvfs");
	fd = open_ok(map, O_CREAT | O_TRUNC | O_WRONLY);
	CHECK(write(fd, m, sizeof(*m)) == sizeof(*m), "map");
	close(fd);
	printf("FILL-OK enospc=%u avail=%lu of %lu\n", m->enospc,
	       (unsigned long)v.f_bavail, (unsigned long)v.f_blocks);
}

static void fill_verify(const char *dir, const char *map)
{
	static struct fill_map m;
	static unsigned char buf[F_NEW_PAGES * PAGE];
	unsigned long pages = 0, files = 0;
	char p[PATH_MAX];
	unsigned int i, w;
	int fd;

	fd = open_ok(map, O_RDONLY);
	CHECK(read_all(fd, &m, sizeof(m), 0, "map") == sizeof(m), "map");
	close(fd);
	path_to(p, dir, "old/big");
	fd = open_ok(p, O_RDONLY);
	for (i = 0; i < F_OLD_PAGES; i++, pages++) {
		CHECK(read_all(fd, buf, PAGE, (off_t)i * PAGE, p) == PAGE,
		      "old/big is short");
		CHECK(is_pattern(buf, PAGE, KEY_OLD + i, m.old_ver[i], 0),
		      "old/big page %u version %u", i, m.old_ver[i]);
	}
	close(fd);
	for (i = 0; i < F_SMALL; i++, files++) {
		path_to(p, dir, "old/s%u", i);
		fd = open_ok(p, O_RDONLY);
		CHECK(read_all(fd, buf, PAGE * 2, 0, p) == 5000, "size of %s",
		      p);
		CHECK(is_pattern(buf, PAGE, KEY_SMALL + i, m.small_ver[i], 0) &&
		      is_pattern(buf + PAGE, 5000 - PAGE, KEY_SMALL + i, 0,
				 PAGE), "%s version %u", p, m.small_ver[i]);
		close(fd);
	}
	for (w = 0; w < m.writers; w++) {
		path_to(p, dir, "n%u/big", w);
		fd = open(p, O_RDONLY);
		if (fd < 0) {
			CHECK(!m.w[w].size && errno == ENOENT, "open %s", p);
			continue;
		}
		CHECK(read_all(fd, buf, sizeof(buf), 0, p) == m.w[w].size,
		      "size of %s", p);
		CHECK(is_pattern(buf, m.w[w].size, KEY_BIG + w, 1, 0),
		      "data of %s", p);
		pages += m.w[w].size / PAGE;
		close(fd);
		for (i = 0; i < m.w[w].made; i++, files++) {
			size_t want = m.w[w].small[i];

			path_to(p, dir, "n%u/f%u", w, i);
			fd = open_ok(p, O_RDONLY);
			CHECK(read_all(fd, buf, 10000, 0, p) == want,
			      "size of %s is not %zu", p, want);
			CHECK(is_pattern(buf, want, KEY_NEW + w * F_NEWSMALL + i,
					 1, 0), "data of %s", p);
			close(fd);
		}
	}
	printf("FILL-VERIFY-OK pages=%lu files=%lu\n", pages, files);
}

/* The files that `fill` expects, before the snapshot (runs on the host). */
static void fill_prepare(const char *dir)
{
	unsigned char buf[2 * PAGE];
	char p[PATH_MAX];
	unsigned int i;
	int fd;

	path_to(p, dir, "old");
	CHECK(!mkdir(p, 0755), "mkdir");
	path_to(p, dir, "old/big");
	fd = open_ok(p, O_CREAT | O_RDWR);
	for (i = 0; i < F_OLD_PAGES; i++) {
		pattern(buf, PAGE, KEY_OLD + i, 0, 0);
		write_all(fd, buf, PAGE, (off_t)i * PAGE, p);
	}
	close(fd);
	for (i = 0; i < F_SMALL; i++) {
		path_to(p, dir, "old/s%u", i);
		fd = open_ok(p, O_CREAT | O_RDWR);
		pattern(buf, 5000, KEY_SMALL + i, 0, 0);
		write_all(fd, buf, 5000, 0, p);
		close(fd);
	}
	sync();
	printf("FILL-PREPARE-OK\n");
}

/* --- freeze ---------------------------------------------------------- */

static void freeze(const char *dir, const char *dev)
{
	static unsigned char buf[300 * PAGE];
	char p[PATH_MAX];
	uint64_t before;
	int dirfd = open_ok(dir, O_RDONLY | O_DIRECTORY);
	int fd, fd2, status;
	pid_t pid;

	path_to(p, dir, "frozen");
	fd = open_ok(p, O_CREAT | O_RDWR);
	path_to(p, dir, "frozen-deleted");
	fd2 = open_ok(p, O_CREAT | O_RDWR);
	pattern(buf, sizeof(buf), 5, 5, 0);
	write_all(fd2, buf, sizeof(buf), 0, "freeze");
	CHECK(!unlink(p), "unlink");
	write_all(fd, buf, sizeof(buf), 0, "freeze");	/* dirty */
	CHECK(!ioctl(dirfd, FIFREEZE, 0), "FIFREEZE");
	before = device_sum(dev);
	/* A writer waits; reads and closing a deleted file go on. */
	pid = fork();
	CHECK(pid >= 0, "fork");
	if (!pid) {
		write_all(fd, "thawed", 6, 0, "freeze");
		_exit(0);
	}
	close(fd2);
	drop_caches();
	CHECK(pread(fd, buf, PAGE, PAGE) == PAGE &&
	      is_pattern(buf, PAGE, 5, 5, PAGE), "read while frozen");
	sleep(4);
	CHECK(!waitpid(pid, &status, WNOHANG), "a write went through");
	CHECK(device_sum(dev) == before, "the device changed while frozen");
	CHECK(!ioctl(dirfd, FITHAW, 0), "FITHAW");
	wait_children(1, "freeze");
	CHECK(!fsync(fd) && pread(fd, buf, 6, 0) == 6 &&
	      !memcmp(buf, "thawed", 6), "after the thaw");
	close(fd);
	close(dirfd);
	printf("FREEZE-OK\n");
}

/* --- abort-data ------------------------------------------------------ */

/*
 * writeback: data writes fail while the file system lives on: fsync tells
 * once per descriptor, a later write works. write, flush: the commit fails.
 * io: the core has long gone on when the device reports a data write as
 * failed; the commit must not follow it.
 */
/*
 * Saving by rename, without fsync, when the new data cannot be written: the
 * rename fails and the old file stays.
 */
static void rename_of_lost_data(const char *dir)
{
	static unsigned char old[20 * PAGE], new[20 * PAGE], got[21 * PAGE];
	char p[PATH_MAX], q[PATH_MAX];
	int fd;

	pattern(old, sizeof(old), 3, 1, 0);
	pattern(new, sizeof(new), 3, 2, 0);
	path_to(q, dir, "document");
	fd = open_ok(q, O_CREAT | O_RDWR);
	write_all(fd, old, sizeof(old), 0, "document");
	CHECK(!fsync(fd), "fsync");
	close(fd);
	path_to(p, dir, "document.new");
	fd = open_ok(p, O_CREAT | O_RDWR);
	write_all(fd, new, sizeof(new), 0, "document.new");
	close(fd);
	set_param("fail_write_after", "1");
	CHECK(rename(p, q) && errno == EIO, "a rename of lost data");
	set_param("fail_write_after", "0");
	CHECK(rename(p, q) && errno == EIO, "a second rename of lost data");
	drop_caches();
	fd = open_ok(q, O_RDONLY);
	CHECK(read_all(fd, got, sizeof(got), 0, "document") == sizeof(old) &&
	      !memcmp(got, old, sizeof(old)), "the old document is gone");
	close(fd);
	/* Written again and saved: now it takes the name. */
	fd = open_ok(p, O_RDWR);
	CHECK(fsync(fd) && errno == EIO, "fsync does not know of the error");
	write_all(fd, new, sizeof(new), 0, "document.new");
	CHECK(!fsync(fd), "fsync");
	close(fd);
	CHECK(!rename(p, q), "rename");
	drop_caches();
	fd = open_ok(q, O_RDONLY);
	CHECK(read_all(fd, got, sizeof(got), 0, "document") == sizeof(new) &&
	      !memcmp(got, new, sizeof(new)), "the new document");
	close(fd);
}

/*
 * syncfs() also starts a commit in the background. On a busy machine it can come
 * late, and would then commit what must be lost, or meet the injected error.
 */
static void kicked_commit_is_over(void)
{
	usleep(500 * 1000);
}

static void abort_data(const char *dir, const char *mode)
{
	static unsigned char buf[200 * PAGE], got[200 * PAGE];
	bool lost = strcmp(mode, "writeback");
	char p[PATH_MAX], q[PATH_MAX];
	int saved, other, dirty, dfd, i;

	path_to(p, dir, "saved");
	saved = open_ok(p, O_CREAT | O_RDWR);
	pattern(buf, sizeof(buf), 1, 1, 0);
	write_all(saved, buf, sizeof(buf), 0, "abort");
	CHECK(!fsync(saved), "fsync");
	path_to(p, dir, "other");
	other = open_ok(p, O_CREAT | O_RDWR);
	path_to(p, dir, "dirty");
	dirty = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!syncfs(dirty), "syncfs");
	kicked_commit_is_over();
	dfd = open_ok(dir, O_RDONLY | O_DIRECTORY);

	if (!lost) {
		int second = open_ok(p, O_RDWR);

		write_all(dirty, buf, 20 * PAGE, 0, "abort");
		set_param("fail_write_after", "1");
		CHECK(fsync(dirty) && errno == EIO, "fsync of failed data");
		set_param("fail_write_after", "0");
		CHECK(!fsync(dirty), "the error came twice");
		CHECK(fsync(second) && errno == EIO,
		      "the other descriptor did not get the error");
		CHECK(!fsync(second) && !fsync(other), "other files");
		write_all(dirty, buf, 20 * PAGE, 0, "again");
		CHECK(!fsync(dirty), "a new write");
		drop_caches();
		CHECK(read_all(dirty, got, sizeof(got), 0, "again") ==
		      20 * PAGE && !memcmp(got, buf, 20 * PAGE), "new data");
		CHECK(syncfs(dirty) && errno == EIO, "syncfs");
		CHECK(!syncfs(dirty), "second syncfs");
		kicked_commit_is_over();
		rename_of_lost_data(dir);
		printf("ABORT-DATA-OK mode=%s\n", mode);
		return;
	}

	/*
	 * Changes in the open batch: other's data (in the core, its pages are
	 * clean) and saved's new content; dirty pages the core never saw.
	 */
	write_all(other, buf, 50 * PAGE, 0, "abort");
	pattern(buf, sizeof(buf), 1, 2, 0);
	write_all(saved, buf, sizeof(buf), 0, "abort");
	if (!strcmp(mode, "io") || !strcmp(mode, "direct"))
		set_param("fail_bio_after", "1");
	if (!strcmp(mode, "direct")) {
		int fd = open_ok(p, O_RDWR | O_DIRECT);

		/* It must not succeed and leave the error to the next commit. */
		errno = 0;
		CHECK(pwrite(fd, buf, 8 * PAGE, 0) < 0 && errno == EIO,
		      "O_DIRECT did not tell of the error: errno %d", errno);
		close(fd);
	}
	CHECK(!sync_file_range(other, 0, 0, SYNC_FILE_RANGE_WRITE |
			       SYNC_FILE_RANGE_WAIT_AFTER), "writeback");
	CHECK(!sync_file_range(saved, 0, 0, SYNC_FILE_RANGE_WRITE |
			       SYNC_FILE_RANGE_WAIT_AFTER), "writeback");
	path_to(q, dir, "renamed");
	path_to(p, dir, "other");
	CHECK(!rename(p, q), "rename");
	/* Make the commit fail: of fsync, which has nothing to write. */
	if (strcmp(mode, "io") && strcmp(mode, "direct"))
		set_param(!strcmp(mode, "flush") ? "fail_flush_after" :
			  "fail_write_after", "1");
	CHECK(fsync(other) && errno == EIO, "fsync of the lost batch");
	set_param("fail_flush_after", "0");
	set_param("fail_write_after", "0");
	write_all(dirty, "", 0, 0, "abort");
	errno = 0;
	i = write(dirty, buf, PAGE);
	CHECK(i < 0 && (errno == EIO || errno == EROFS),
	      "a write after the abort gave %d", i);
	/* Every fsync of every descriptor fails, for good. */
	for (i = 0; i < 3; i++) {
		int fds[] = { saved, other, dirty, dfd }, n;

		for (n = 0; n < 4; n++) {
			errno = 0;
			CHECK(fsync(fds[n]) && errno == EIO, "fsync %d", n);
			CHECK(fdatasync(fds[n]) && errno == EIO,
			      "fdatasync %d", n);
		}
	}
	CHECK(syncfs(dirty) && errno == EIO, "syncfs after the abort");
	CHECK(ftruncate(dirty, 1) && (errno == EIO || errno == EROFS),
	      "truncate after the abort");
	path_to(p, dir, "new");
	CHECK(open(p, O_CREAT | O_RDWR, 0644) < 0, "create after the abort");
	/* What was saved before can be read, once the cache is gone. */
	drop_caches();
	CHECK(read_all(saved, got, sizeof(got), 0, "saved") == sizeof(got),
	      "size of the saved file");
	CHECK(is_pattern(got, sizeof(got), 1, 1, 0), "the saved data");
	printf("ABORT-DATA-OK mode=%s\n", mode);
}

/*
 * Thousands of single pages far apart, saved by one fsync, as a database does
 * it, while changing calls get no memory that the kernel may refuse. (It does
 * so to a killed task when memory is short.)
 */
static void scattered(const char *dir, unsigned long pages)
{
	unsigned char buf[PAGE], got[PAGE];
	char p[PATH_MAX];
	unsigned long i;
	int fd, pass;

	path_to(p, dir, "db");
	fd = open_ok(p, O_CREAT | O_RDWR);
	set_param("fail_large_alloc", "1");
	for (pass = 0; pass < 2; pass++) {
		for (i = 0; i < pages; i++) {
			pattern(buf, PAGE, 11, pass, i);
			write_all(fd, buf, PAGE, 2 * PAGE * i, "scattered");
		}
		CHECK(!fsync(fd), "fsync");
	}
	set_param("fail_large_alloc", "0");
	drop_caches();
	for (i = 0; i < pages; i++)
		CHECK(read_all(fd, got, PAGE, 2 * PAGE * i, "scattered") == PAGE &&
		      is_pattern(got, PAGE, 11, 1, i), "page %lu", i);
	close(fd);
	printf("SCATTERED-OK pages=%lu\n", pages);
}

/*
 * Writers append records to one file until the volume is full, again and
 * again: what one write() took is in one piece in the file, also when there
 * was space for a part of it only.
 */
#define A_WRITERS	3
#define A_RECORD	(16 * PAGE)
#define A_MAX		(1 << 16)	/* writes of one writer in one round */

struct append_log {
	unsigned int n[A_WRITERS];
	unsigned int len[A_WRITERS][A_MAX];
};

static void append_writer(const char *path, int w, struct append_log *log)
{
	static uint32_t rec[A_RECORD / 4];
	int fd = open_ok(path, O_WRONLY | O_APPEND);
	unsigned int i, n;
	ssize_t got;

	/* A short record frees nothing, so all writers end soon. */
	for (n = 0; n < A_MAX; n++) {
		for (i = 0; i < ARRAY_SIZE(rec); i++)
			rec[i] = (w + 1) << 24 | n;
		got = write(fd, rec, sizeof(rec));
		if (got < 0) {
			CHECK(errno == ENOSPC, "append");
			break;
		}
		CHECK(got && got % 4 == 0, "append of %zd bytes", got);
		log->len[w][n] = got;
		log->n[w] = n + 1;
	}
	exit(0);
}

static void append_full(const char *dir, int rounds)
{
	struct append_log *log = mmap(NULL, sizeof(*log), PROT_READ | PROT_WRITE,
				      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	unsigned long parts = 0;
	uint32_t *map;
	char p[PATH_MAX];
	int fd, r, w;

	CHECK(log != MAP_FAILED, "mmap");
	path_to(p, dir, "log");
	fd = open_ok(p, O_CREAT | O_RDWR);
	for (r = 0; r < rounds; r++) {
		unsigned int seen[A_WRITERS] = { 0 };
		size_t size, at = 0, total = 0, i;

		CHECK(!ftruncate(fd, 0) && !fsync(fd), "truncate");
		memset(log->n, 0, sizeof(log->n));
		fflush(stdout);
		for (w = 0; w < A_WRITERS; w++)
			if (!fork())
				append_writer(p, w, log);
		wait_children(A_WRITERS, "append");
		size = size_of(p);
		CHECK(size > A_RECORD, "round %d: no space from the start", r);
		map = mmap(NULL, size, PROT_READ, MAP_SHARED, fd, 0);
		CHECK(map != MAP_FAILED, "mmap");
		while (at < size) {
			uint32_t id = map[at / 4];
			unsigned int n = id & 0xffffff, len;

			w = (int)(id >> 24) - 1;
			CHECK(w >= 0 && w < A_WRITERS && n < log->n[w],
			      "round %d: %#x at %zu", r, id, at);
			len = log->len[w][n];
			CHECK(n == seen[w]++, "round %d: record %u of writer %d is in pieces, or came late", r, n, w);
			CHECK(at + len <= size, "round %d: short file", r);
			for (i = 0; i < len / 4; i++)
				CHECK(map[at / 4 + i] == id,
				      "round %d: %#x in record %#x at %zu of %u bytes",
				      r, map[at / 4 + i], id, i * 4, len);
			parts += len < A_RECORD;
			at += len;
			total++;
		}
		for (w = 0; w < A_WRITERS; w++)
			CHECK(seen[w] == log->n[w], "round %d: writer %d", r, w);
		munmap(map, size);
	}
	close(fd);
	CHECK(parts, "no write was short: the volume never got full");
	printf("APPEND-FULL-OK rounds=%d short=%lu\n", rounds, parts);
}

/* Lose dirty pages of @fd in the background, without an abort. */
static void lose_data(int fd)
{
	static unsigned char buf[20 * PAGE];

	pattern(buf, sizeof(buf), 5, 5, 0);
	write_all(fd, buf, sizeof(buf), 0, "lose_data");
	set_param("fail_write_after", "1");
	/* It may return the error, but leaves it for fsync. */
	sync_file_range(fd, 0, 0, SYNC_FILE_RANGE_WRITE);
	sleep(1);
	set_param("fail_write_after", "0");
}

static bool is_readonly(const char *dir)
{
	struct statvfs st;

	CHECK(!statvfs(dir, &st), "statvfs");
	return st.f_flag & ST_RDONLY;
}

/* What sysrq-u does: also with writers and deleted open files. */
static void force_readonly(const char *dir)
{
	int i;

	put_file("/proc/sysrq-trigger", "u");
	for (i = 0; i < 100 && !is_readonly(dir); i++)
		usleep(100000);
	CHECK(is_readonly(dir), "sysrq-u");
}

/*
 * Data was lost, then the file system became read-only: fsync still has to
 * say so, once per descriptor, also to a program that opens the file later.
 */
static void fsync_readonly(const char *dir)
{
	char p[PATH_MAX], q[PATH_MAX];
	int fd, other;

	path_to(p, dir, "lost");
	path_to(q, dir, "good");
	other = open_ok(q, O_CREAT | O_RDWR);
	write_all(other, "good", 4, 0, "good");
	fd = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!syncfs(fd), "syncfs");
	close(other);
	lose_data(fd);
	close(fd);
	CHECK(!mount(NULL, dir, NULL, MS_REMOUNT | MS_RDONLY, NULL),
	      "remount read-only");
	fd = open_ok(p, O_RDONLY);
	CHECK(fsync(fd) && errno == EIO, "fsync does not tell of lost data");
	CHECK(!fsync(fd), "the error came twice");
	close(fd);
	other = open_ok(q, O_RDONLY);
	CHECK(!fsync(other), "fsync of a good file");
	close(other);

	/* Forced, with a writer. */
	CHECK(!mount(NULL, dir, NULL, MS_REMOUNT, NULL), "remount");
	fd = open_ok(p, O_RDWR);
	lose_data(fd);
	force_readonly(dir);
	CHECK(fsync(fd) && errno == EIO, "fsync after a forced remount");
	CHECK(!fsync(fd), "the error came twice");
	close(fd);
	printf("FSYNC-READONLY-OK\n");
}

/* Dirty pages that the core has not seen when the batch is lost. */
static void abort_dirty(const char *dir)
{
	static unsigned char buf[2000 * PAGE];
	char p[PATH_MAX];
	int fd, other;

	pattern(buf, sizeof(buf), 9, 9, 0);
	path_to(p, dir, "lost");
	fd = open_ok(p, O_CREAT | O_RDWR);
	path_to(p, dir, "trigger");
	other = open_ok(p, O_CREAT | O_RDWR);
	CHECK(!syncfs(fd), "syncfs");
	write_all(fd, buf, sizeof(buf), 0, "abort-dirty");
	CHECK(!fchmod(other, 0600), "chmod");
	set_param("fail_flush_after", "1");
	CHECK(fsync(other) && errno == EIO, "fsync");
	set_param("fail_flush_after", "0");
	CHECK(fsync(fd) && errno == EIO, "fsync of dirty pages");
	/* Writeback gives the pages up; nobody may call them saved. */
	sync();
	sleep(1);
	CHECK(fsync(fd) && errno == EIO, "second fsync of dirty pages");
	CHECK(sync_file_range(fd, 0, 0, SYNC_FILE_RANGE_WRITE |
			      SYNC_FILE_RANGE_WAIT_AFTER) && errno == EIO,
	      "sync_file_range of dirty pages");
	printf("ABORT-DATA-OK mode=dirty\n");
	/* Left open and dirty: umount must cope. */
}

/* Nothing succeeds that would have to reach the disk, and nothing hangs. */
static void given_up(const char *dir)
{
	int dfd = open(dir, O_RDONLY | O_DIRECTORY);
	struct statfs sfs;
	char p[PATH_MAX];
	int i;

	/*
	 * If the error came when the ACL of the directory was read, nobody can
	 * tell any more who may open it.
	 */
	CHECK(dfd >= 0 || errno == EIO, "open %s", dir);
	path_to(p, dir, "new");
	for (i = 0; i < 2; i++) {
		CHECK(mkdir(p, 0755) && (errno == EIO || errno == EROFS),
		      "mkdir after the error");
		CHECK(open(p, O_CREAT | O_RDWR, 0644) < 0 &&
		      (errno == EIO || errno == EROFS),
		      "a new file after the error");
		if (dfd >= 0)
			CHECK(fsync(dfd) && errno == EIO,
			      "fsync after the error");
	}
	if (dfd >= 0) {
		CHECK(syncfs(dfd) && errno == EIO, "syncfs after the error");
		close(dfd);
	}
	sync();
	drop_caches();
	statfs(dir, &sfs);
	printf("GIVEN-UP-OK\n");
}

/* --- crash ----------------------------------------------------------- */

#define K_INPLACE	8	/* files overwritten in place */
#define K_PAGES		24	/* their size */
#define CUT_MAX		100000	/* longest "cut", past its data */
#define K_SAVED		8	/* files saved by rename */
#define K_LOG_MAX	(3 << 20)

/* One line per durable change: a reset can only cut the last one. */
static void ack(const char *what, unsigned int key, uint64_t n)
{
	char line[80];
	int len = snprintf(line, sizeof(line), "\nACK %s %u %llu.\n", what,
			   key, (unsigned long long)n);

	CHECK(write(1, line, len) == len, "ack");
}

/* A saved file: version, size and the pattern of the version. */
static size_t saved_file(unsigned char *buf, unsigned int key, uint64_t ver)
{
	uint64_t head[2];
	size_t len = 16 + word(key, ver, 0) % (word(key, ver, 1) % 3 ?
					       3000 : 150000);

	head[0] = ver;
	head[1] = len;
	pattern(buf, len, key, ver, 0);
	memcpy(buf, head, 16);
	return len;
}

static void save_by_rename(const char *dir, const char *kind, unsigned int key,
			   uint64_t ver, bool sync_it)
{
	static unsigned char buf[200000];
	size_t len = saved_file(buf, key, ver);
	char p[PATH_MAX], q[PATH_MAX];
	int fd, dfd;

	path_to(p, dir, "%s%u.tmp", kind, key);
	path_to(q, dir, "%s%u", kind, key);
	fd = open_ok(p, O_CREAT | O_TRUNC | O_WRONLY);
	write_all(fd, buf, len, 0, p);
	if (sync_it)
		CHECK(!fsync(fd), "fsync %s", p);
	close(fd);
	CHECK(!rename(p, q), "rename %s", p);
	if (!sync_it)
		return;
	dfd = open_ok(dir, O_RDONLY | O_DIRECTORY);
	CHECK(!fsync(dfd), "fsync of the directory");
	close(dfd);
	ack(kind, key, ver);
}

static void crash_worker(const char *dir, int kind)
{
	unsigned char buf[K_PAGES * PAGE];
	char p[PATH_MAX];
	uint64_t i, size = 0;
	int fd;

	for (i = 1;; i++) {
		unsigned int key = below(K_INPLACE);

		switch (kind) {
		case 0:		/* overwrite in place, whole pages, fsync */
			path_to(p, dir, "place%u", key);
			fd = open_ok(p, O_CREAT | O_WRONLY);
			pattern(buf, sizeof(buf), key, i, 0);
			write_all(fd, buf, sizeof(buf), 0, p);
			CHECK(!(i % 2 ? fsync(fd) : fdatasync(fd)), "fsync");
			close(fd);
			ack("place", key, i);
			break;
		case 7: {	/* the same through a mapping, fd closed */
			unsigned char *map;

			path_to(p, dir, "mapped%u", key);
			fd = open_ok(p, O_CREAT | O_RDWR);
			CHECK(!ftruncate(fd, sizeof(buf)), "ftruncate");
			map = mmap(NULL, sizeof(buf), PROT_READ | PROT_WRITE,
				   MAP_SHARED, fd, 0);
			CHECK(map != MAP_FAILED, "mmap");
			if (i % 3)
				close(fd);
			pattern(buf, sizeof(buf), 50 + key, i, 0);
			/* Half, writeback, the other half and half again. */
			memcpy(map, buf, sizeof(buf) / 2);
			if (below(2))
				sync();
			memcpy(map, buf, sizeof(buf));
			CHECK(!(i % 3 ? msync(map, sizeof(buf), MS_SYNC) :
				fsync(fd)), "msync");
			if (!(i % 3))
				close(fd);
			munmap(map, sizeof(buf));
			ack("mapped", key, i);
			break;
		}
		case 1:		/* save by rename */
			save_by_rename(dir, "safe", key, i, true);
			break;
		case 2:
			/*
			 * The same without fsync, over a file that is there:
			 * the data goes before the rename. (A rename to a new
			 * name does not wait for data, as on ext4.)
			 */
			if (i <= K_SAVED)
				save_by_rename(dir, "lazy", i - 1, i, true);
			else
				save_by_rename(dir, "lazy", key, i, false);
			break;
		case 3:		/* a log: fsync now and then */
		case 4: {	/* O_DSYNC */
			size_t len = 1 + below(6000);

			path_to(p, dir, kind == 3 ? "log" : "dsync");
			if (size + len > K_LOG_MAX)
				pause();
			fd = open_ok(p, O_CREAT | O_WRONLY | O_APPEND |
				     (kind == 4 ? O_DSYNC : 0));
			pattern(buf, len, 77 + kind, 1, size);
			write_all(fd, buf, len, size, p);
			size += len;
			if (kind == 4) {
				ack("dsync", 0, size);
			} else if (!below(4)) {
				CHECK(!fsync(fd), "fsync");
				ack("log", 0, size);
			}
			close(fd);
			break;
		}
		case 5:	{	/* size changes, deletions: for fsck */
			path_to(p, dir, "churn%u", key);
			fd = open_ok(p, O_CREAT | O_RDWR);
			write_all(fd, buf, 1 + below(sizeof(buf) - 1),
				  below(1 << 20), p);
			CHECK(!ftruncate(fd, below(1 << 20)), "ftruncate");
			if (!below(3))
				CHECK(!unlink(p), "unlink");
			if (!below(20))
				sync();
			close(fd);
			break;
		}
		default: {	/* 6: shrink with fsync: the tail stays gone */
			uint64_t len = 1 + below(CUT_MAX);

			path_to(p, dir, "cut");
			fd = open_ok(p, O_CREAT | O_RDWR);
			pattern(buf, sizeof(buf), 500, 1, 0);
			write_all(fd, buf, sizeof(buf), 0, p);
			CHECK(!ftruncate(fd, len) && !fsync(fd), "cut");
			ack("cut", 0, len);
			/* The next round starts from an empty file. */
			CHECK(!ftruncate(fd, 0) && !fsync(fd), "cut");
			ack("cut", 0, 0);
			close(fd);
		}
		}
	}
}

#define K_WORKERS 8

static void crash_write(const char *dir, uint64_t seed)
{
	int kind;

	for (kind = 0; kind < K_WORKERS; kind++) {
		pid_t pid = fork();

		CHECK(pid >= 0, "fork");
		if (!pid) {
			seed_rng(seed * 100 + kind);
			crash_worker(dir, kind);
		}
	}
	wait_children(1, "crash-write");
}

static uint64_t acked[6][K_SAVED];
static uint64_t cut_last = UINT64_MAX;

static void read_acks(const char *path)
{
	static const char *const kinds[] = { "place", "safe", "log", "dsync",
					     "lazy", "mapped" };
	FILE *f = fopen(path, "r");
	char line[200], what[20], dot;
	unsigned int key, i;
	unsigned long long n;

	CHECK(f, "open %s", path);
	while (fgets(line, sizeof(line), f)) {
		if (sscanf(line, "ACK %19s %u %llu%c", what, &key, &n,
			   &dot) != 4 || dot != '.' || key >= K_SAVED)
			continue;
		if (!strcmp(what, "cut"))
			cut_last = n;
		for (i = 0; i < 6; i++)
			if (!strcmp(what, kinds[i]) && acked[i][key] < n)
				acked[i][key] = n;
	}
	fclose(f);
}

/* Every word of the page is of version @ver or a later one. */
static bool newer_words(const unsigned char *page, uint64_t key, uint64_t ver,
			uint64_t off)
{
	uint64_t w, n;
	unsigned int i;

	for (i = 0; i < PAGE; i += 8) {
		memcpy(&w, page + i, 8);
		for (n = ver; n < ver + 100; n++)
			if (w == word(key, n, (off + i) / 8))
				break;
		if (n == ver + 100)
			return false;
	}
	return true;
}

static void crash_verify(const char *dir, const char *acks)
{
	static unsigned char buf[K_LOG_MAX + PAGE], want[200000];
	unsigned long pages = 0, files = 0;
	char p[PATH_MAX];
	unsigned int key, i, pg;
	size_t len;
	int fd, k;

	read_acks(acks);
	/* In place: every page is the last synced version or a newer one. */
	for (i = 0; i < 2 * K_INPLACE; i++) {
		bool mapped = i >= K_INPLACE;
		uint64_t ver, n, id;

		key = i % K_INPLACE;
		ver = acked[mapped ? 5 : 0][key];
		id = mapped ? 50 + key : key;
		path_to(p, dir, "%s%u", mapped ? "mapped" : "place", key);
		fd = open(p, O_RDONLY);
		if (fd < 0) {
			CHECK(!ver && errno == ENOENT, "open %s", p);
			continue;
		}
		len = read_all(fd, buf, sizeof(buf), 0, p);
		close(fd);
		if (!ver)
			continue;
		CHECK(len == K_PAGES * PAGE, "size of %s: %zu", p, len);
		for (pg = 0; pg < K_PAGES; pg++, pages++) {
			for (n = ver; n < ver + 100; n++)
				if (is_pattern(buf + pg * PAGE, PAGE, id, n,
					       pg * PAGE))
					break;
			/* A store may be under way when the page is written. */
			if (n == ver + 100 && mapped &&
			    newer_words(buf + pg * PAGE, id, ver, pg * PAGE))
				continue;
			CHECK(n < ver + 100, "%s page %u is not version %llu",
			      p, pg, (unsigned long long)ver);
		}
	}
	/* By rename: one whole version; with fsync not an older one. */
	for (k = 0; k < 2; k++) {
		for (key = 0; key < K_SAVED; key++) {
			uint64_t ver = acked[k ? 4 : 1][key], head[2];

			path_to(p, dir, "%s%u", k ? "lazy" : "safe", key);
			fd = open(p, O_RDONLY);
			if (fd < 0) {
				CHECK(!ver && errno == ENOENT, "open %s", p);
				continue;
			}
			len = read_all(fd, buf, sizeof(buf), 0, p);
			close(fd);
			CHECK(len >= 16, "%s has %zu bytes", p, len);
			memcpy(head, buf, 16);
			CHECK(head[0] >= ver && head[1] == len &&
			      saved_file(want, key, head[0]) == len &&
			      !memcmp(buf, want, len),
			      "%s is torn: version %llu, synced %llu", p,
			      (unsigned long long)head[0],
			      (unsigned long long)ver);
			files++;
		}
	}
	/* Logs: everything synced, and nothing but what was appended. */
	for (k = 0; k < 2; k++) {
		uint64_t least = acked[2 + k][0];

		path_to(p, dir, k ? "dsync" : "log");
		fd = open(p, O_RDONLY);
		if (fd < 0) {
			CHECK(!least && errno == ENOENT, "open %s", p);
			continue;
		}
		len = read_all(fd, buf, sizeof(buf), 0, p);
		close(fd);
		CHECK(len >= least, "%s has %zu of %llu bytes", p, len,
		      (unsigned long long)least);
		CHECK(is_pattern(buf, len, 80 + k, 1, 0), "data of %s", p);
		pages += len / PAGE;
	}
	/* cut: some length with the right start; synced lengths alternate. */
	path_to(p, dir, "cut");
	fd = open(p, O_RDONLY);
	CHECK(fd >= 0 || cut_last == UINT64_MAX, "open %s", p);
	if (fd >= 0) {
		len = read_all(fd, buf, sizeof(buf), 0, p);
		close(fd);
		/* (One that was synced, but not yet acknowledged.) */
		CHECK(cut_last != 0 || len <= CUT_MAX,
		      "cut has %zu bytes", len);
		CHECK(cut_last == UINT64_MAX || !cut_last || !len ||
		      len == cut_last, "cut has %zu bytes, synced %llu", len,
		      (unsigned long long)cut_last);
		for (i = K_PAGES * PAGE; i < len; i++)
			CHECK(!buf[i], "cut: byte %u", i);
		if (len > K_PAGES * PAGE)
			len = K_PAGES * PAGE;
		/*
		 * Synced: the data. Otherwise a commit may have the new size
		 * before the data, which then reads as zeros.
		 */
		for (i = 0; i * PAGE < len; i++) {
			static const unsigned char zero[PAGE];
			size_t n = len - i * PAGE < PAGE ? len - i * PAGE : PAGE;
			bool synced = cut_last && len == cut_last;

			CHECK(is_pattern(buf + i * PAGE, n, 500, 1, i * PAGE) ||
			      (!synced && !memcmp(buf + i * PAGE, zero, n)),
			      "cut, page %u of %zu bytes", i, len);
		}
	}
	printf("CRASH-VERIFY-OK pages=%lu files=%lu\n", pages, files);
}

/* --- mem ------------------------------------------------------------- */

/* Take and touch memory for ever. The OOM killer takes this process first. */
static pid_t start_hog(size_t len)
{
	pid_t pid = fork();
	size_t i;
	int adj;

	CHECK(pid >= 0, "fork");
	if (pid)
		return pid;
	adj = open("/proc/self/oom_score_adj", O_WRONLY);
	CHECK(adj >= 0 && write(adj, "1000", 4) == 4, "oom_score_adj");
	for (;;) {
		char *m = mmap(NULL, len, PROT_READ | PROT_WRITE,
			       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

		CHECK(m != MAP_FAILED, "a hog's mmap");
		for (i = 0; i < len; i += PAGE)
			m[i] = i;
		usleep(200000);
		munmap(m, len);
	}
}

/* Write through a shared mapping. */
static void store(int fd, const void *buf, size_t len, off_t off)
{
	void *map;

	CHECK(!ftruncate(fd, off + len), "ftruncate");
	map = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, off);
	CHECK(map != MAP_FAILED, "mmap");
	memcpy(map, buf, len);
	munmap(map, len);
}

/*
 * Four writers, two of them through mappings, write <total> MiB in all, two
 * hogs hold and touch memory, and everything is read back. A hog that is killed
 * for lack of memory is started again; a writer may not fail.
 */
static void mem(const char *dir, unsigned long total, unsigned long hog)
{
	unsigned long per = total / 4, i;
	unsigned char *buf = malloc(1 << 20);
	char p[PATH_MAX];
	pid_t hogs[2], pid;
	int w, fd, status, killed = 0;

	for (w = 0; w < 2; w++)
		hogs[w] = start_hog((hog / 2) << 20);
	for (w = 0; w < 4; w++) {
		pid = fork();
		CHECK(pid >= 0, "fork");
		if (pid)
			continue;
		path_to(p, dir, "m%d", w);
		fd = open_ok(p, O_CREAT | O_RDWR);
		for (i = 0; i < per; i++) {
			pattern(buf, 1 << 20, 900 + w, 1, i << 20);
			if (w == 1 || w == 2)
				store(fd, buf, 1 << 20, i << 20);
			else
				write_all(fd, buf, 1 << 20, i << 20, p);
			if (w == 3) {	/* also many small files */
				char q[PATH_MAX];
				int j;

				for (j = 0; j < 20; j++) {
					int s;

					path_to(q, dir, "s%lu", i * 20 + j);
					s = open_ok(q, O_CREAT | O_RDWR);
					write_all(s, buf, 3000, 0, q);
					close(s);
				}
			}
		}
		if (w == 0)
			CHECK(!fsync(fd), "fsync under pressure");
		close(fd);
		_exit(0);
	}
	for (w = 0; w < 4;) {
		pid = wait(&status);
		CHECK(pid > 0, "wait");
		if (pid == hogs[0] || pid == hogs[1]) {
			CHECK(WIFSIGNALED(status), "a hog stopped");
			killed++;
			hogs[pid == hogs[1]] = start_hog((hog / 2) << 20);
			continue;
		}
		CHECK(WIFEXITED(status) && !WEXITSTATUS(status),
		      "a writer ended with %#x", status);
		w++;
	}
	printf("MEM-WRITTEN hogs_killed=%d\n", killed);
	fflush(stdout);
	sync();
	for (w = 0; w < 4; w++) {
		path_to(p, dir, "m%d", w);
		fd = open_ok(p, O_RDONLY);
		for (i = 0; i < per; i++) {
			CHECK(read_all(fd, buf, 1 << 20, i << 20, p) ==
			      1 << 20, "%s is short", p);
			CHECK(is_pattern(buf, 1 << 20, 900 + w, 1, i << 20),
			      "%s, MiB %lu", p, i);
		}
		close(fd);
	}
	for (w = 0; w < 2; w++)
		kill(hogs[w], SIGKILL);
	while (wait(&status) > 0)
		;
	printf("MEM-OK MiB=%lu\n", per * 4);
}

static uint64_t blocks_free(const char *dir)
{
	struct statvfs st;

	CHECK(!statvfs(dir, &st), "statvfs");
	return st.f_bfree;
}

/* Wait until at least @want blocks are free. */
static void wait_free(const char *dir, uint64_t want, const char *what)
{
	int fd = open_ok(dir, O_RDONLY), i;

	for (i = 0; i < 60 && blocks_free(dir) < want; i++) {
		CHECK(!syncfs(fd), "syncfs");
		usleep(250000);
	}
	close(fd);
	CHECK(blocks_free(dir) >= want, "%s: %llu blocks free, not %llu", what,
	      (unsigned long long)blocks_free(dir), (unsigned long long)want);
}

/*
 * Deleted files are open while a forced remount (sysrq-u) makes the file
 * system read-only. Closing them writes nothing there, and their space is free
 * soon after it is writable again. One that is still open then keeps its data.
 */
static void forced_release(const char *dir, const char *dev)
{
	static unsigned char buf[1 << 20], got[1 << 20];
	const uint64_t each = 15 * sizeof(buf) / PAGE;
	uint64_t before, sum;
	char p[PATH_MAX];
	int fd[2], sub, i, m;

	path_to(p, dir, "sub");
	CHECK(!mkdir(p, 0755), "mkdir");
	sub = open_ok(p, O_RDONLY | O_DIRECTORY);
	CHECK(!syncfs(sub), "syncfs");
	before = blocks_free(dir);
	pattern(buf, sizeof(buf), 9, 9, 0);
	for (i = 0; i < 2; i++) {
		path_to(p, dir, "f%d", i);
		fd[i] = open_ok(p, O_RDWR | O_CREAT);
		for (m = 0; m < 15; m++)
			write_all(fd[i], buf, sizeof(buf),
				  (off_t)m * sizeof(buf), "f");
	}
	CHECK(!syncfs(sub), "syncfs");
	CHECK(blocks_free(dir) + 2 * each <= before, "the files take no space");
	for (i = 0; i < 2; i++) {
		path_to(p, dir, "f%d", i);
		CHECK(!unlink(p), "unlink");
	}
	path_to(p, dir, "sub");
	CHECK(!rmdir(p), "rmdir");
	CHECK(!syncfs(sub), "syncfs");

	force_readonly(dir);
	sum = device_sum(dev);
	close(fd[0]);
	close(sub);
	sleep(1);
	CHECK(device_sum(dev) == sum, "a write to a read-only file system");
	CHECK(!mount(NULL, dir, NULL, MS_REMOUNT, NULL), "remount");
	wait_free(dir, before - each - 64, "closed while read-only");
	put_file("/proc/sys/vm/drop_caches", "3");
	for (m = 0; m < 15; m++)
		CHECK(read_all(fd[1], got, sizeof(got), (off_t)m * sizeof(got),
			       "f1") == sizeof(got) &&
		      !memcmp(buf, got, sizeof(got)), "data of the open file");
	close(fd[1]);
	wait_free(dir, before - 64, "closed after the remount");
	printf("FORCED-RELEASE-OK\n");
}

static void bad_name(const char *dir, const char *name)
{
	struct stat st;
	char p[PATH_MAX];
	int fd;

	path_to(p, dir, "%s", name);
	fd = open(p, O_RDWR | O_CREAT, 0644);
	if (fd >= 0) {	/* what the file system must not let happen */
		static char buf[9000];

		write_all(fd, buf, sizeof(buf), 0, name);
		CHECK(!close(fd), "close %s", name);
		put_file("/proc/sys/vm/drop_caches", "2");
		CHECK(!stat(p, &st), "stat %s", name);
		fail("%s was opened; %lld of 9000 bytes are left", name,
		     (long long)st.st_size);
	}
	CHECK(errno == EUCLEAN, "open %s", name);
	CHECK(stat(p, &st) && errno == EUCLEAN, "stat %s", name);
	CHECK(unlink(p) && errno == EUCLEAN, "unlink %s", name);
}

/*
 * On a damaged volume: "zero" and "zerodir" have one name and a link count of
 * 0, "low" and "low2" are one file with a count of 1. Without a link the VFS
 * takes an inode for deleted and drops what was written to it.
 */
static void link_count(const char *dir)
{
	static unsigned char buf[9000], got[9000];
	char p[PATH_MAX], q[PATH_MAX];
	struct stat st;
	int fd, other;

	bad_name(dir, "zero");
	path_to(p, dir, "zerodir");
	CHECK(open(p, O_RDONLY | O_DIRECTORY) < 0 && errno == EUCLEAN, "zerodir");

	/* Its last counted link goes while it is open, and one name is left. */
	path_to(p, dir, "low");
	fd = open_ok(p, O_RDWR);
	CHECK(!unlink(p), "unlink low");
	bad_name(dir, "low2");
	close(fd);

	/* A deleted open file has no link either, and goes on working. */
	pattern(buf, sizeof(buf), 7, 7, 0);
	path_to(p, dir, "deleted");
	fd = open_ok(p, O_RDWR | O_CREAT);
	CHECK(!unlink(p), "unlink deleted");
	write_all(fd, buf, sizeof(buf), 0, "deleted");
	CHECK(!fsync(fd), "fsync deleted");
	put_file("/proc/sys/vm/drop_caches", "3");
	snprintf(q, sizeof(q), "/proc/self/fd/%d", fd);
	other = open_ok(q, O_RDWR);
	CHECK(read_all(other, got, sizeof(got), 0, "deleted") == sizeof(got) &&
	      !memcmp(buf, got, sizeof(got)), "data of a deleted file");
	CHECK(!fstat(other, &st) && !st.st_nlink, "fstat deleted");
	close(fd);
	close(other);

	path_to(p, dir, "good");
	fd = open_ok(p, O_RDWR);
	write_all(fd, buf, sizeof(buf), 0, "good");
	close(fd);
	put_file("/proc/sys/vm/drop_caches", "2");
	fd = open_ok(p, O_RDONLY);
	CHECK(read_all(fd, got, sizeof(got), 0, "good") == sizeof(got) &&
	      !memcmp(buf, got, sizeof(got)), "data of a good file");
	close(fd);
	printf("LINK-COUNT-OK\n");
}

/* EXT4_IOC_SHUTDOWN; again on a volume that is down already: nothing. */
static void shut_down(const char *dir, uint32_t how, bool again)
{
	uint32_t wrong = 3;
	int fd = open(dir, O_RDONLY | O_DIRECTORY);

	CHECK(fd >= 0, "open %s", dir);
	CHECK(ioctl(fd, _IOR('X', 125, uint32_t), &wrong) == -1 &&
	      errno == EINVAL, "shutdown with an unknown flag");
	CHECK(!ioctl(fd, _IOR('X', 125, uint32_t), &how), "shutdown %u", how);
	/* Who opened it before hears of the error, once. */
	errno = 0;
	CHECK(again || (syncfs(fd) == -1 && errno == EIO),
	      "syncfs after a shutdown");
	close(fd);
}

/*
 * Files whose new size the volume gets at once while their data is only in the page
 * cache: truncate to the size they have and to a larger one, fallocate and clone
 * behind the data. After a crash the size must not be there without the data.
 */
static void sizes(const char *dir, bool verify)
{
	enum { DATA = 40000, MORE = 1 << 16 };
	static const char *const names[] = {
		"same", "larger", "fallocate", "clone", "source",
	};
	static unsigned char buf[DATA], got[2 * MORE + 1];
	char p[PATH_MAX];
	unsigned int i;
	int fd, src = -1;

	path_to(p, dir, "source");
	if (!verify) {
		pattern(buf, sizeof(buf), 4, 4, 0);
		src = open_ok(p, O_RDWR | O_CREAT);
		write_all(src, buf, sizeof(buf), 0, p);
		CHECK(!ftruncate(src, MORE) && !fsync(src), "prepare %s", p);
	}
	for (i = 0; i < (verify ? 5u : 4u); i++) {
		struct file_clone_range range = {
			.src_fd = src, .src_length = MORE, .dest_offset = MORE,
		};
		size_t size = i == 0 ? DATA : i == 1 || i == 4 ? MORE : 2 * MORE;
		size_t at;

		path_to(p, dir, names[i]);
		pattern(buf, sizeof(buf), i, i, 0);
		if (verify) {
			ssize_t n;

			fd = open_ok(p, O_RDONLY);
			n = read_all(fd, got, sizeof(got), 0, p);
			CHECK((size_t)n == size, "%s: %zd bytes", p, n);
			CHECK(!memcmp(got, buf, DATA), "%s: lost data", p);
			if (i == 3)
				pattern(buf, sizeof(buf), 4, 4, 0);
			for (at = DATA; at < size; at++)
				CHECK(got[at] == (i == 3 && at >= MORE &&
						  at < MORE + DATA ?
						  buf[at - MORE] : 0),
				      "%s: byte %zu", p, at);
			close(fd);
			continue;
		}
		fd = open_ok(p, O_RDWR | O_CREAT);
		write_all(fd, buf, sizeof(buf), 0, p);
		if (i < 2)
			CHECK(!ftruncate(fd, size), "truncate %s", p);
		else if (i == 2)
			CHECK(!fallocate(fd, 0, MORE, MORE), "fallocate");
		else
			CHECK(!ioctl(fd, FICLONERANGE, &range), "clone");
		close(fd);
	}
	if (src >= 0)
		close(src);
	printf("SIZES-OK\n");
}

int main(int argc, char **argv)
{
	const char *cmd = argc > 2 ? argv[1] : "";
	const char *dir = argc > 2 ? argv[2] : "";

	setvbuf(stdout, NULL, _IOLBF, 0);
	some_compressed = !strcmp(cmd, "workload-compressed");
	if ((some_compressed || !strcmp(cmd, "workload")) && argc == 5)
		workload(dir, strtoull(argv[3], NULL, 0),
			 strtoul(argv[4], NULL, 0));
	else if (!strcmp(cmd, "semantics"))
		semantics(dir);
	else if (!strcmp(cmd, "concurrent"))
		concurrent(dir);
	else if (!strcmp(cmd, "capability"))
		capability(dir);
	else if (!strcmp(cmd, "fill-prepare"))
		fill_prepare(dir);
	else if (!strcmp(cmd, "fill") && argc == 5 && atoi(argv[4]) > 0 &&
		 atoi(argv[4]) <= F_WRITERS)
		fill(dir, argv[3], atoi(argv[4]));
	else if (!strcmp(cmd, "fill-verify") && argc == 4)
		fill_verify(dir, argv[3]);
	else if (!strcmp(cmd, "freeze") && argc == 4)
		freeze(dir, argv[3]);
	else if (!strcmp(cmd, "scattered") && argc == 4)
		scattered(dir, strtoul(argv[3], NULL, 0));
	else if (!strcmp(cmd, "append-full") && argc == 4)
		append_full(dir, atoi(argv[3]));
	else if (!strcmp(cmd, "shutdown") && argc >= 4)
		shut_down(dir, strtoul(argv[3], NULL, 0), argc == 5);
	else if (!strcmp(cmd, "sizes") && argc == 4)
		sizes(dir, !strcmp(argv[3], "verify"));
	else if (!strcmp(cmd, "fsync-readonly"))
		fsync_readonly(dir);
	else if (!strcmp(cmd, "forced-release") && argc == 4)
		forced_release(dir, argv[3]);
	else if (!strcmp(cmd, "link-count"))
		link_count(dir);
	else if (!strcmp(cmd, "abort-data") && argc == 4 &&
		 !strcmp(argv[3], "dirty"))
		abort_dirty(dir);
	else if (!strcmp(cmd, "abort-data") && argc == 4)
		abort_data(dir, argv[3]);
	else if (!strcmp(cmd, "given-up") && argc == 3)
		given_up(dir);
	else if (!strcmp(cmd, "crash-write") && argc == 4)
		crash_write(dir, strtoull(argv[3], NULL, 0));
	else if (!strcmp(cmd, "crash-verify") && argc == 4)
		crash_verify(dir, argv[3]);
	else if (!strcmp(cmd, "mem") && argc == 5)
		mem(dir, strtoul(argv[3], NULL, 0), strtoul(argv[4], NULL, 0));
	else
		fail("usage: see the head of vm-rw-data.c");
	return 0;
}
