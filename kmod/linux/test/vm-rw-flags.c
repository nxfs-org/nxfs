/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * The attributes "immutable" and "append only" (chattr +i, +a), for
 * run-rw-data.sh.
 *
 *   make <mnt>    make files and directories in <mnt>/p, set the attributes,
 *                 and check what they forbid and allow
 *   check <mnt>   the same checks after a new mount
 *   clear <mnt>   take the attributes away: everything works again
 *
 * With THROUGH_FUSE in the environment, <mnt> is a mount of the FUSE program:
 * statx(2) does not show the attributes there, no file is cloned, and what was
 * open before can still be written.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/falloc.h>
#include <linux/fs.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#define I	FS_IMMUTABLE_FL
#define A	FS_APPEND_FL
#define C	FS_COMPR_FL

static int tests;
static int fuse;

static void die(const char *what)
{
	printf("FAIL: %s: %s\n", what, strerror(errno));
	exit(1);
}

#define OK(call)							\
	do {								\
		tests++;						\
		errno = 0;						\
		if ((call) < 0)						\
			die(#call);					\
	} while (0)
#define FAILS(err, call)						\
	do {								\
		tests++;						\
		errno = 0;						\
		if ((call) >= 0 || errno != (err))			\
			die("must fail with " #err ": " #call);		\
	} while (0)
#define REFUSED(call)	FAILS(EPERM, call)

static int opened(const char *path, int flags)
{
	int fd = open(path, flags, 0644);

	if (fd >= 0)
		close(fd);
	return fd;
}

static void put(const char *path)
{
	int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0644);

	if (fd < 0 || write(fd, "0123456789", 10) != 10 || close(fd))
		die(path);
}

static int set(const char *path, unsigned int flags)
{
	int fd = open(path, O_RDONLY | O_NOFOLLOW), ret, err;

	if (fd < 0)
		die(path);
	ret = ioctl(fd, FS_IOC_SETFLAGS, &flags);
	err = errno;
	close(fd);
	errno = err;
	return ret;
}

/* What lsattr, the other call and statx say. */
static void is(const char *path, unsigned int want)
{
	int fd = open(path, O_RDONLY);
	unsigned int flags = 0;
	struct fsxattr x = { 0 };
	struct statx st;
	unsigned int both = STATX_ATTR_IMMUTABLE | STATX_ATTR_APPEND;

	if (fd < 0 || ioctl(fd, FS_IOC_GETFLAGS, &flags) ||
	    ioctl(fd, FS_IOC_FSGETXATTR, &x) ||
	    statx(fd, "", AT_EMPTY_PATH, STATX_BASIC_STATS, &st))
		die(path);
	close(fd);
	tests++;
	if (flags != want ||
	    x.fsx_xflags != ((want & I ? FS_XFLAG_IMMUTABLE : 0) |
			     (want & A ? FS_XFLAG_APPEND : 0)) ||
	    (!fuse && ((st.stx_attributes_mask & both) != both ||
		       (st.stx_attributes & both) !=
			       ((want & I ? STATX_ATTR_IMMUTABLE : 0) |
				(want & A ? STATX_ATTR_APPEND : 0))))) {
		printf("FAIL: %s: flags %x (want %x), xflags %x, statx %llx\n",
		       path, flags, want, x.fsx_xflags,
		       (unsigned long long)st.stx_attributes);
		exit(1);
	}
}

static int copy_into(const char *path, int flags)
{
	int from = open("src", O_RDONLY), to = open(path, flags);
	int ret = to < 0 ? -1 : ioctl(to, FICLONE, from), err = errno;

	close(from);
	if (to >= 0)
		close(to);
	errno = err;
	return ret;
}

static void neither(const char *path)
{
	struct timespec old[2] = { { 1000, 0 }, { 1000, 0 } };
	struct timespec mtime[2] = { { 0, UTIME_OMIT }, { 1000, 0 } };

	REFUSED(opened(path, O_WRONLY));
	REFUSED(opened(path, O_RDWR));
	REFUSED(opened(path, O_WRONLY | O_TRUNC));
	REFUSED(truncate(path, 3));
	REFUSED(chmod(path, 0600));
	REFUSED(chown(path, 1, 1));
	REFUSED(utimensat(AT_FDCWD, path, old, 0));
	REFUSED(utimensat(AT_FDCWD, path, mtime, 0));
	REFUSED(setxattr(path, "user.x", "1", 1, 0));
	REFUSED(removexattr(path, "user.there"));
	REFUSED(unlink(path));
	REFUSED(rename(path, "other"));
	REFUSED(rename("src", path));
	REFUSED(renameat2(AT_FDCWD, "src", AT_FDCWD, path, RENAME_EXCHANGE));
	REFUSED(link(path, "other"));
	if (!fuse)
		REFUSED(copy_into(path, O_WRONLY));
	OK(opened(path, O_RDONLY));
	FAILS(ENOENT, access("other", F_OK));
}

static void check(void)
{
	struct timespec now;
	char buf[64];
	int fd;

	is("i", I);
	is("a", A);
	is("ic", I | C);
	is("di", I);
	is("da", A);
	neither("i");
	neither("ic");
	neither("a");

	REFUSED(opened("i", O_WRONLY | O_APPEND));
	REFUSED(utimensat(AT_FDCWD, "i", NULL, 0));
	REFUSED(chown("i", -1, -1));
	OK(chown("a", -1, -1));
	OK(utimensat(AT_FDCWD, "a", NULL, 0));
	OK(fd = open("a", O_RDWR | O_APPEND));
	OK(write(fd, "+", 1));
	OK(pwrite(fd, "+", 1, 0));	/* goes to the end, too */
	REFUSED(ftruncate(fd, 0));
	REFUSED(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0,
			  4096));
	OK(fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, 8192));
	OK(pread(fd, buf, 10, 0));
	if (memcmp(buf, "0123456789", 10))
		die("the first bytes of a");
	close(fd);

	/* An immutable directory; what is in its files is not protected. */
	REFUSED(opened("di/new", O_CREAT | O_WRONLY));
	REFUSED(mkdir("di/new", 0755));
	REFUSED(mknod("di/new", S_IFIFO | 0644, 0));
	REFUSED(symlink("x", "di/new"));
	REFUSED(link("src", "di/new"));
	REFUSED(rename("src", "di/new"));
	REFUSED(unlink("di/f"));
	REFUSED(rmdir("di/d"));
	REFUSED(rename("di/f", "di/g"));
	REFUSED(rename("di/f", "g"));
	REFUSED(rename("di", "dj"));
	REFUSED(rmdir("di"));
	if (!fuse)
		REFUSED(opened("di", O_TMPFILE | O_RDWR));
	REFUSED(setxattr("di", "user.x", "1", 1, 0));
	FAILS(ENOENT, unlink("di/new"));
	OK(opened("di/f", O_WRONLY));

	/* One that only gets new names. */
	REFUSED(unlink("da/f"));
	REFUSED(rmdir("da/d"));
	REFUSED(rename("da/f", "da/g"));
	REFUSED(rename("da/f", "g"));
	REFUSED(rename("src", "da/f"));
	REFUSED(rename("da", "db"));
	REFUSED(chmod("da", 0700));
	/* Names that no check before has used: they cannot be deleted. */
	clock_gettime(CLOCK_REALTIME, &now);
	snprintf(buf, sizeof(buf), "da/new%lld.%09ld", (long long)now.tv_sec,
		 now.tv_nsec);
	OK(opened(buf, O_CREAT | O_EXCL | O_WRONLY));
	REFUSED(unlink(buf));
	snprintf(buf, sizeof(buf), "da/dir%lld.%09ld", (long long)now.tv_sec,
		 now.tv_nsec);
	OK(mkdir(buf, 0755));
}

static sigjmp_buf back;

static void on_bus(int sig)
{
	(void)sig;
	siglongjmp(back, 1);
}

/* A file that was open, and mapped, when it became immutable. */
static void open_before(void)
{
	int fd = open("late", O_CREAT | O_RDWR, 0644), src;
	char *map, got[10];
	volatile int hit = 0;

	OK(fd);
	OK(write(fd, "0123456789", 10));
	map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (map == MAP_FAILED)
		die("mmap");
	map[0] = 'M';
	OK(set("late", I));
	REFUSED(write(fd, "x", 1));
	REFUSED(pwrite(fd, "x", 1, 0));
	REFUSED(ftruncate(fd, 0));
	REFUSED(fallocate(fd, 0, 0, 8192));
	REFUSED(fchmod(fd, 0600));
	OK(src = open("src", O_RDONLY));
	REFUSED(ioctl(fd, FICLONE, src));
	REFUSED(copy_file_range(src, NULL, fd, NULL, 5, 0));
	close(src);
	signal(SIGBUS, on_bus);
	if (!sigsetjmp(back, 1))
		map[1] = 'x';
	else
		hit = 1;
	signal(SIGBUS, SIG_DFL);
	tests++;
	if (!hit)
		die("a store into the mapping of an immutable file");
	OK(fsync(fd));
	OK(pread(fd, got, 10, 0));
	if (memcmp(got, "M123456789", 10))
		die("data of the file that was mapped");
	munmap(map, 4096);
	close(fd);
	OK(set("late", 0));
	OK(unlink("late"));
}

/* A write still takes the setuid bit away from a file that can only grow. */
static void setuid_file(void)
{
	struct stat st;
	int fd;

	put("su");
	OK(chown("su", 1000, 1000));
	OK(chmod("su", 04755));
	OK(set("su", A));
	OK(seteuid(1000));
	OK(fd = open("su", O_WRONLY | O_APPEND));
	OK(write(fd, "+", 1));
	OK(fallocate(fd, 0, 0, 8192));
	OK(fstat(fd, &st));
	if (st.st_mode & 06000)
		die("setuid bit after a write");
	close(fd);
	OK(seteuid(0));
	OK(set("su", 0));
	OK(unlink("su"));
}

/* FS_IOC_FSSETXATTR, which does not know about compression. */
static void other_call(void)
{
	struct fsxattr x = { .fsx_xflags = FS_XFLAG_APPEND };
	int fd;

	put("x");
	OK(set("x", C));
	OK(fd = open("x", O_RDONLY));
	OK(ioctl(fd, FS_IOC_FSSETXATTR, &x));
	is("x", A | C);
	x.fsx_xflags = 0;
	OK(ioctl(fd, FS_IOC_FSSETXATTR, &x));
	is("x", C);
	x.fsx_xflags = FS_XFLAG_NODUMP;
	FAILS(EOPNOTSUPP, ioctl(fd, FS_IOC_FSSETXATTR, &x));
	is("x", C);
	close(fd);
	OK(unlink("x"));
}

/* Without CAP_LINUX_IMMUTABLE the attributes stay as they are. */
static void other_user(void)
{
	put("mine");
	OK(chown("mine", 1000, 1000));
	OK(seteuid(1000));
	REFUSED(set("mine", I));
	REFUSED(set("mine", A));
	OK(set("mine", C));
	REFUSED(set("i", 0));
	OK(seteuid(0));
	is("mine", C);
	OK(unlink("mine"));
}

int main(int argc, char **argv)
{
	if (argc != 3 || chdir(argv[2]))
		return 2;
	fuse = getenv("THROUGH_FUSE") != NULL;
	if (!strcmp(argv[1], "make")) {
		OK(mkdir("p", 0755));
		OK(chdir("p"));
		put("src");
		put("i");
		put("a");
		put("ic");
		OK(mkdir("di", 0755));
		OK(mkdir("di/d", 0755));
		put("di/f");
		OK(mkdir("da", 0755));
		OK(mkdir("da/d", 0755));
		put("da/f");
		OK(setxattr("i", "user.there", "1", 1, 0));
		OK(setxattr("a", "user.there", "1", 1, 0));
		OK(setxattr("ic", "user.there", "1", 1, 0));
		FAILS(EOPNOTSUPP, set("i", FS_NODUMP_FL));
		FAILS(EOPNOTSUPP, set("i", I | FS_NOATIME_FL));
		FAILS(EOPNOTSUPP, set("di", I | C));
		is("i", 0);
		is("di", 0);
		OK(set("i", I));
		OK(set("a", A));
		OK(set("ic", I | C));
		OK(set("di", I));
		OK(set("da", A));
		check();
		if (!fuse)
			open_before();
		other_call();
		setuid_file();
		other_user();
	} else {
		OK(chdir("p"));
		check();
	}
	if (!strcmp(argv[1], "clear")) {
		OK(set("i", 0));
		OK(set("a", 0));
		OK(set("ic", C));
		OK(set("di", 0));
		OK(set("da", 0));
		is("i", 0);
		is("ic", C);
		OK(truncate("i", 3));
		OK(truncate("a", 3));
		OK(chmod("ic", 0600));
		OK(rename("src", "i"));
		OK(rename("a", "di/a"));
		OK(unlink("di/a"));
		OK(unlink("di/f"));
		OK(rmdir("di/d"));
		OK(rmdir("di"));
		OK(rename("da", "db"));
		OK(unlink("db/f"));
		OK(unlink("i"));
		OK(unlink("ic"));
	}
	printf("FLAGS-OK %s%s %d\n", argv[1], fuse ? " (FUSE)" : "", tests);
	return 0;
}
