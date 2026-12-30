/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Allocations that fail (run-rw-mem.sh, on a kernel with failslab and
 * fail_page_alloc). A call may then fail with ENOMEM; what it did not do must
 * leave the file as it was, and everything that succeeded must be there. fsync
 * and writeback may not fail: they have what they need.
 *
 *   vm-rw-faults <dir> <seed> <operations>
 */
#include "vm-common.h"

#include <setjmp.h>

#define F_FILES	6
#define F_MAX	(100 * PAGE)
#define DBG	"/sys/kernel/debug/"

static sigjmp_buf bus_jump;

static void on_bus(int sig)
{
	(void)sig;
	siglongjmp(bus_jump, 1);
}

static bool try_store(unsigned char *to, const unsigned char *from, size_t len)
{
	if (sigsetjmp(bus_jump, 1))
		return false;
	memcpy(to, from, len);
	return true;
}

static void set_fault(const char *kind, const char *key, const char *val)
{
	char p[PATH_MAX];

	path_to(p, DBG, "%s/%s", kind, key);
	put_file(p, val);
}

/* This task fails allocations, or not. (Opening the file could fail, too.) */
static void faults(bool on)
{
	static int fd = -1;

	if (fd < 0)
		fd = open_ok("/proc/self/make-it-fail", O_WRONLY);
	CHECK(pwrite(fd, on ? "1" : "0", 1, 0) == 1, "make-it-fail");
}

/* So do the kernel threads that write back and run the core. */
static void faulty_kworkers(void)
{
	DIR *d = opendir("/proc");
	struct dirent *e;
	char p[PATH_MAX], comm[32];
	int fd, n = 0;

	CHECK(d, "/proc");
	while ((e = readdir(d))) {
		ssize_t len;

		if (e->d_name[0] < '1' || e->d_name[0] > '9')
			continue;
		path_to(p, "/proc", "%s/comm", e->d_name);
		fd = open(p, O_RDONLY);
		if (fd < 0)
			continue;
		len = read(fd, comm, sizeof(comm) - 1);
		close(fd);
		if (len <= 0 || strncmp(comm, "kworker", 7))
			continue;
		path_to(p, "/proc", "%s/make-it-fail", e->d_name);
		fd = open(p, O_WRONLY);
		if (fd < 0)
			continue;
		n += write(fd, "1", 1) == 1;
		close(fd);
	}
	closedir(d);
	CHECK(n, "no kworker");
}

struct ffile {
	unsigned char *data;
	size_t size;
	int fd;
	char path[PATH_MAX];
};

static unsigned long failed, done;

/* Count the result of a call; only ENOMEM is an excuse. */
static bool went(bool ok, const char *what)
{
	int err = errno;

	if (ok) {
		done++;
		return true;
	}
	failed++;
	faults(false);
	errno = err;
	CHECK(err == ENOMEM, "%s", what);
	faults(true);
	return false;
}

static void verify(struct ffile *f, const char *what)
{
	static unsigned char buf[F_MAX + PAGE];
	size_t i, n = 0;

	faults(false);
	n = read_all(f->fd, buf, sizeof(buf), 0, what);
	CHECK(n == f->size, "%s: %s has %zu bytes, not %zu", what, f->path, n,
	      f->size);
	for (i = 0; i < n; i++)
		CHECK(buf[i] == f->data[i], "%s: %s byte %zu is %#x, not %#x",
		      what, f->path, i, buf[i], f->data[i]);
	faults(true);
}

/* Make or remove a name; it must then be there, or not, as the call said. */
static void one_name(const char *dir, const char *file)
{
	static mode_t names[12];	/* the type of what is there */
	unsigned int i = below(12);
	char p[PATH_MAX];
	struct stat st;
	mode_t type = names[i];
	bool ok;

	path_to(p, dir, "name%u", i);
	if (type) {
		ok = went(!(type == S_IFDIR ? rmdir(p) : unlink(p)), "remove");
		if (ok)
			names[i] = 0;
	} else {
		static const mode_t types[] = { S_IFDIR, S_IFLNK, S_IFIFO,
						S_IFREG };

		type = types[below(4)];
		ok = went(!(type == S_IFDIR ? mkdir(p, 0755) :
			    type == S_IFLNK ? symlink("target", p) :
			    type == S_IFIFO ? mkfifo(p, 0644) :
			    link(file, p)), "make a name");
		if (ok)
			names[i] = type;
	}
	faults(false);
	ok = !lstat(p, &st);
	CHECK(ok || errno == ENOENT, "lstat %s", p);
	CHECK(names[i] ? ok && (st.st_mode & S_IFMT) == names[i] : !ok,
	      "%s is %s, after a call that %s", p, ok ? "there" : "not there",
	      names[i] ? "made it" : "removed it or failed");
	faults(true);
}

int main(int argc, char **argv)
{
	static const char *const kinds[] = { "failslab", "fail_page_alloc" };
	struct sigaction sa = { .sa_handler = on_bus, .sa_flags = SA_NODEFER };
	static unsigned char buf[F_MAX];
	struct ffile files[F_FILES];
	unsigned long op, ops;
	const char *dir;
	char q[PATH_MAX];
	unsigned int i;

	setvbuf(stdout, NULL, _IOLBF, 0);
	CHECK(argc == 4, "usage: vm-rw-faults <dir> <seed> <operations>");
	dir = argv[1];
	seed_rng(strtoull(argv[2], NULL, 0));
	ops = strtoul(argv[3], NULL, 0);
	if (access(DBG "failslab/probability", W_OK)) {
		printf("FAULTS-SKIPPED: a kernel without failslab\n");
		return 0;
	}
	CHECK(!sigaction(SIGBUS, &sa, NULL), "sigaction");
	faults(false);
	for (i = 0; i < F_FILES; i++) {
		files[i].data = calloc(1, F_MAX);
		files[i].size = 0;
		path_to(files[i].path, dir, "f%u", i);
		files[i].fd = open_ok(files[i].path, O_CREAT | O_RDWR);
	}
	for (i = 0; i < 2; i++) {
		set_fault(kinds[i], "task-filter", "Y");
		set_fault(kinds[i], "ignore-gfp-wait", "N");
		set_fault(kinds[i], "verbose", "0");
		set_fault(kinds[i], "times", "-1");
		set_fault(kinds[i], "probability", i ? "2" : "5");
	}
	set_fault("fail_page_alloc", "min-order", "0");
	set_fault("fail_page_alloc", "ignore-gfp-highmem", "N");
	faulty_kworkers();
	faults(true);
	for (op = 1; op <= ops; op++) {
		struct ffile *f = &files[below(F_FILES)];
		size_t off = below(F_MAX), len = 1 + below(20000);
		unsigned char *m;
		ssize_t n;
		int fd;

		if (len > F_MAX - off)
			len = F_MAX - off;
		switch (below(14)) {
		case 0 ... 3:
			pattern(buf, len, 1, op, off);
			n = pwrite(f->fd, buf, len, off);
			if (!went(n > 0, "pwrite"))
				break;
			if (off > f->size)
				memset(f->data + f->size, 0, off - f->size);
			memcpy(f->data + off, buf, n);
			if (off + n > f->size)
				f->size = off + n;
			break;
		case 4:
			len = below(F_MAX);
			if (!went(!ftruncate(f->fd, len), "ftruncate"))
				break;
			if (len > f->size)
				memset(f->data + f->size, 0, len - f->size);
			f->size = len;
			break;
		case 5 ... 6:	/* stores, page by page: each is there or not */
			if (off >= f->size)
				break;
			m = mmap(NULL, F_MAX, PROT_READ | PROT_WRITE,
				 MAP_SHARED, f->fd, 0);
			if (!went(m != MAP_FAILED, "mmap"))
				break;
			if (len > f->size - off)
				len = f->size - off;
			pattern(buf, len, 2, op, off);
			while (len) {
				size_t part = PAGE - off % PAGE;

				if (part > len)
					part = len;
				if (try_store(m + off, buf, part))
					memcpy(f->data + off, buf, part);
				else
					failed++;
				memmove(buf, buf + part, len - part);
				off += part;
				len -= part;
			}
			munmap(m, F_MAX);
			break;
		case 7:
			n = fsync(f->fd);
			faults(false);
			CHECK(!n, "fsync");
			faults(true);
			break;
		case 8:
			faults(false);
			drop_caches();
			faults(true);
			break;
		case 9:		/* a new file over the old one */
			path_to(q, dir, "new");
			fd = open(q, O_CREAT | O_TRUNC | O_RDWR, 0644);
			if (!went(fd >= 0, "open"))
				break;
			pattern(buf, len, 3, op, 0);
			n = pwrite(fd, buf, len, 0);
			if (!went(n > 0, "pwrite") ||
			    !went(!rename(q, f->path), "rename")) {
				close(fd);
				break;
			}
			close(f->fd);
			f->fd = fd;
			memcpy(f->data, buf, n);
			f->size = n;
			break;
		case 10 ... 11:
			one_name(dir, files[0].path);
			break;
		default:
			n = pread(f->fd, buf, len, off);
			if (!went(n >= 0, "pread"))
				break;
			faults(false);
			CHECK(off + n <= f->size || !n, "pread past the end");
			CHECK(!n || !memcmp(buf, f->data + off, n),
			      "operation %lu: pread at %zu", op, off);
			faults(true);
		}
		if (op % 500 == 0)
			verify(f, "in between");
	}
	for (i = 0; i < F_FILES; i++)
		verify(&files[i], "at the end");
	faults(false);
	for (i = 0; i < F_FILES; i++)
		CHECK(!fsync(files[i].fd), "fsync");
	for (i = 0; i < 2; i++)
		set_fault(kinds[i], "probability", "0");
	drop_caches();
	for (i = 0; i < F_FILES; i++)
		verify(&files[i], "from the disk");
	CHECK(failed > ops / 100, "only %lu calls failed", failed);
	printf("FAULTS-OK operations=%lu failed=%lu\n", done, failed);
	return 0;
}
