/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static helper for NXFS Read-write metadata VM tests
 * (kmod/linux/test/run-rw-meta.sh). Also runnable directly on the host
 * against a FUSE mount for byte-for-byte metadata parity checks.
 *
 * Subcommands:
 *   mount-rw <dev> <mnt> [comma-opts]   Mount via fsopen/fsconfig("rw")/fsmount
 *   mount-bare <dev> <mnt>              Legacy mount(2) with flags=0, data=NULL
 *   workload <mnt> [uid gid]            Deterministic metadata workload (FUSE & kmod)
 *   priv <mnt>                          Privileged ops, refusals, freeze, open-unlinked,
 *                                       O_TMPFILE, RENAME_WHITEOUT
 *   orphan-crash <mnt>                  Hold open-unlinked file+dir across QEMU reset
 *   fuzz <mnt> <seed>                   Metadata fuzzing with durable fsync markers
 *   verify-fuzz <mnt> <max_seq>         Verify every fsynced checkpoint 1..max_seq
 *   abort-test <mnt> <write|flush>      Inject write/flush -EIO and verify sticky abort
 */
#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/un.h>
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
#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE	(1U << 0)
#endif
#ifndef RENAME_EXCHANGE
#define RENAME_EXCHANGE		(1U << 1)
#endif
#ifndef RENAME_WHITEOUT
#define RENAME_WHITEOUT		(1U << 2)
#endif
#ifndef FSOPEN_CLOEXEC
#define FSOPEN_CLOEXEC		0x00000001
#endif
#ifndef FSMOUNT_CLOEXEC
#define FSMOUNT_CLOEXEC		0x00000001
#endif
#ifndef MOVE_MOUNT_F_EMPTY_PATH
#define MOVE_MOUNT_F_EMPTY_PATH	0x00000004
#endif
#ifndef FSCONFIG_SET_FLAG
#define FSCONFIG_SET_FLAG	0
#endif
#ifndef FSCONFIG_SET_STRING
#define FSCONFIG_SET_STRING	1
#endif
#ifndef FSCONFIG_CMD_CREATE
#define FSCONFIG_CMD_CREATE	6
#endif
#ifndef ST_RDONLY
#define ST_RDONLY		1
#endif
#ifndef __NR_move_mount
#define __NR_move_mount		429
#endif
#ifndef __NR_fsopen
#define __NR_fsopen		430
#endif
#ifndef __NR_fsconfig
#define __NR_fsconfig		431
#endif
#ifndef __NR_fsmount
#define __NR_fsmount		432
#endif

#define FIXED_SEC	1700000000L
#define NXFS_MAGIC_VAL	0x4e584653ULL

static void die(const char *msg)
{
	fprintf(stderr, "FAIL: %s: errno=%d (%s)\n", msg, errno,
		strerror(errno));
	exit(1);
}

static void die_msg(const char *msg)
{
	fprintf(stderr, "FAIL: %s\n", msg);
	exit(1);
}

static int sys_fsopen(const char *fsname, unsigned int flags)
{
	return (int)syscall(__NR_fsopen, fsname, flags);
}

static int sys_fsconfig(int fd, unsigned int cmd, const char *key,
			const void *value, int aux)
{
	return (int)syscall(__NR_fsconfig, fd, cmd, key, value, aux);
}

static int sys_fsmount(int fd, unsigned int flags, unsigned int attr_flags)
{
	return (int)syscall(__NR_fsmount, fd, flags, attr_flags);
}

static int sys_move_mount(int from_dfd, const char *from_path,
			  int to_dfd, const char *to_path, unsigned int flags)
{
	return (int)syscall(__NR_move_mount, from_dfd, from_path,
			    to_dfd, to_path, flags);
}

static int do_mount_rw(const char *dev, const char *mnt, const char *opts)
{
	int fsfd, mfd;

	fsfd = sys_fsopen("nxfs", FSOPEN_CLOEXEC);
	if (fsfd < 0)
		die("fsopen(nxfs)");
	if (sys_fsconfig(fsfd, FSCONFIG_SET_STRING, "source", dev, 0) < 0)
		die("fsconfig(source)");
	if (sys_fsconfig(fsfd, FSCONFIG_SET_FLAG, "rw", NULL, 0) < 0)
		die("fsconfig(rw)");

	if (opts && opts[0]) {
		char *copy = strdup(opts);
		char *tok, *save = NULL;

		if (!copy)
			die("strdup");
		for (tok = strtok_r(copy, ",", &save); tok;
		     tok = strtok_r(NULL, ",", &save)) {
			char *eq = strchr(tok, '=');

			if (eq) {
				*eq = '\0';
				if (sys_fsconfig(fsfd, FSCONFIG_SET_STRING,
						 tok, eq + 1, 0) < 0)
					die("fsconfig(kv)");
			} else {
				if (sys_fsconfig(fsfd, FSCONFIG_SET_FLAG,
						 tok, NULL, 0) < 0)
					die("fsconfig(flag)");
			}
		}
		free(copy);
	}

	if (sys_fsconfig(fsfd, FSCONFIG_CMD_CREATE, NULL, NULL, 0) < 0)
		die("fsconfig(CMD_CREATE)");
	mfd = sys_fsmount(fsfd, FSMOUNT_CLOEXEC, 0);
	if (mfd < 0)
		die("fsmount");
	if (sys_move_mount(mfd, "", AT_FDCWD, mnt,
			   MOVE_MOUNT_F_EMPTY_PATH) < 0)
		die("move_mount");
	close(mfd);
	close(fsfd);
	printf("MOUNT-RW-OK %s\n", mnt);
	fflush(stdout);
	return 0;
}

static int do_mount_bare(const char *dev, const char *mnt)
{
	if (mount(dev, mnt, "nxfs", 0, NULL) != 0)
		die("mount(bare)");
	printf("MOUNT-BARE-OK %s\n", mnt);
	fflush(stdout);
	return 0;
}

static void join_path(char *out, size_t cap, const char *base, const char *rel)
{
	int n = snprintf(out, cap, "%s/%s", base, rel);

	if (n < 0 || (size_t)n >= cap)
		die_msg("path overflow");
}

static void create_empty(const char *base, const char *rel, mode_t mode)
{
	char p[PATH_MAX];
	int fd;

	join_path(p, sizeof(p), base, rel);
	fd = open(p, O_CREAT | O_EXCL | O_RDWR, mode);
	if (fd < 0)
		die(rel);
	if (close(fd) != 0)
		die("close");
}

static void set_fixed_time(const char *base, const char *rel)
{
	char p[PATH_MAX];
	struct timespec ts[2] = {
		{ .tv_sec = FIXED_SEC, .tv_nsec = 0 },
		{ .tv_sec = FIXED_SEC, .tv_nsec = 0 },
	};

	join_path(p, sizeof(p), base, rel);
	if (utimensat(AT_FDCWD, p, ts, AT_SYMLINK_NOFOLLOW) != 0)
		die(rel);
}

static int do_workload(const char *mnt, int has_ids, uid_t uid, gid_t gid)
{
	char p1[PATH_MAX], p2[PATH_MAX];
	char long_target[4096];
	char rl_buf[4096];
	struct stat st;
	struct sockaddr_un sun;
	int fd, sfd;
	ssize_t n;

	umask(0);
	if (has_ids) {
		if (chown(mnt, uid, gid) != 0)
			die("chown(mnt)");
		if (setgid(gid) != 0)
			die("setgid");
		if (setuid(uid) != 0)
			die("setuid");
	}

	/* 1. Directories & S_ISGID inheritance */
	join_path(p1, sizeof(p1), mnt, "d1");
	if (mkdir(p1, 0755) != 0)
		die("mkdir d1");
	join_path(p1, sizeof(p1), mnt, "d2");
	if (mkdir(p1, 0755) != 0)
		die("mkdir d2");
	join_path(p1, sizeof(p1), mnt, "d1/sub");
	if (mkdir(p1, 0750) != 0)
		die("mkdir d1/sub");
	join_path(p1, sizeof(p1), mnt, "d_sgid");
	/* mkdir(2) ignores S_ISGID in its mode argument. */
	if (mkdir(p1, 0755) != 0 || chmod(p1, 02755) != 0)
		die("mkdir d_sgid");
	join_path(p1, sizeof(p1), mnt, "d_sgid/sub_inh");
	if (mkdir(p1, 0750) != 0)
		die("mkdir d_sgid/sub_inh");
	if (lstat(p1, &st) != 0)
		die("lstat d_sgid/sub_inh");
	if (!(st.st_mode & S_ISGID))
		die_msg("d_sgid/sub_inh did not inherit S_ISGID");
	join_path(p1, sizeof(p1), mnt, "d_rm");
	if (mkdir(p1, 0700) != 0)
		die("mkdir d_rm");

	/* 2. Regular files */
	create_empty(mnt, "f1", 0644);
	create_empty(mnt, "f2", 0640);
	create_empty(mnt, "f_over", 0600);
	create_empty(mnt, "d1/a", 0644);
	create_empty(mnt, "d_sgid/kid", 0640);
	create_empty(mnt, "f_unlk", 0644);

	/* 3. FIFO & UNIX socket (unprivileged mknod/bind) */
	join_path(p1, sizeof(p1), mnt, "fifo0");
	if (mkfifo(p1, 0640) != 0)
		die("mkfifo fifo0");
	join_path(p1, sizeof(p1), mnt, "sock0");
	sfd = socket(AF_UNIX, SOCK_STREAM, 0);
	if (sfd < 0)
		die("socket");
	memset(&sun, 0, sizeof(sun));
	sun.sun_family = AF_UNIX;
	if (strlen(p1) >= sizeof(sun.sun_path))
		die_msg("sock0 path too long for sun_path");
	strcpy(sun.sun_path, p1);
	if (bind(sfd, (struct sockaddr *)&sun, sizeof(sun)) != 0)
		die("bind sock0");
	close(sfd);
	if (chmod(p1, 0660) != 0)
		die("chmod sock0");

	/* 4. Symlinks: short, dangling, and 4095-byte extent-backed */
	join_path(p1, sizeof(p1), mnt, "sym_short");
	if (symlink("f1", p1) != 0)
		die("symlink sym_short");
	join_path(p1, sizeof(p1), mnt, "sym_dang");
	if (symlink("no/such/target", p1) != 0)
		die("symlink sym_dang");
	memset(long_target, 'X', 4095);
	long_target[4095] = '\0';
	join_path(p1, sizeof(p1), mnt, "sym_long");
	if (symlink(long_target, p1) != 0)
		die("symlink sym_long");
	n = readlink(p1, rl_buf, sizeof(rl_buf));
	if (n != 4095 || memcmp(rl_buf, long_target, 4095) != 0)
		die_msg("readlink sym_long mismatch");

	/* 5. Hard links + unlink + rmdir */
	join_path(p1, sizeof(p1), mnt, "f1");
	join_path(p2, sizeof(p2), mnt, "f1_hl");
	if (link(p1, p2) != 0)
		die("link f1 -> f1_hl");
	if (lstat(p1, &st) != 0 || st.st_nlink != 2)
		die_msg("f1 nlink != 2 after link");
	join_path(p1, sizeof(p1), mnt, "d1/a");
	join_path(p2, sizeof(p2), mnt, "d2/a_hl");
	if (link(p1, p2) != 0)
		die("link d1/a -> d2/a_hl");

	join_path(p1, sizeof(p1), mnt, "f_unlk");
	if (unlink(p1) != 0)
		die("unlink f_unlk");
	join_path(p1, sizeof(p1), mnt, "f1_hl");
	if (unlink(p1) != 0)
		die("unlink f1_hl");
	join_path(p1, sizeof(p1), mnt, "f1");
	if (lstat(p1, &st) != 0 || st.st_nlink != 1)
		die_msg("f1 nlink != 1 after unlink");

	join_path(p1, sizeof(p1), mnt, "d_rm");
	if (rmdir(p1) != 0)
		die("rmdir d_rm");
	join_path(p1, sizeof(p1), mnt, "d1");
	if (rmdir(p1) == 0 || errno != ENOTEMPTY)
		die_msg("rmdir non-empty d1 did not return ENOTEMPTY");

	/* 6. Rename: plain, cross-dir, overwrite, NOREPLACE, EXCHANGE, WHITEOUT */
	join_path(p1, sizeof(p1), mnt, "f2");
	join_path(p2, sizeof(p2), mnt, "f2_ren");
	if (rename(p1, p2) != 0)
		die("rename f2 -> f2_ren");
	join_path(p1, sizeof(p1), mnt, "f2_ren");
	join_path(p2, sizeof(p2), mnt, "f_over");
	if (rename(p1, p2) != 0)
		die("rename overwrite f_over");
	join_path(p1, sizeof(p1), mnt, "d1/a");
	join_path(p2, sizeof(p2), mnt, "d2/a_moved");
	if (rename(p1, p2) != 0)
		die("rename d1/a -> d2/a_moved");
	join_path(p1, sizeof(p1), mnt, "d1/sub");
	join_path(p2, sizeof(p2), mnt, "d2/sub_moved");
	if (rename(p1, p2) != 0)
		die("rename d1/sub -> d2/sub_moved");

	join_path(p1, sizeof(p1), mnt, "f_over");
	join_path(p2, sizeof(p2), mnt, "f1");
	if (renameat2(AT_FDCWD, p1, AT_FDCWD, p2, RENAME_NOREPLACE) == 0 ||
	    errno != EEXIST)
		die_msg("RENAME_NOREPLACE onto existing did not return EEXIST");

	join_path(p2, sizeof(p2), mnt, "f_nr");
	if (renameat2(AT_FDCWD, p1, AT_FDCWD, p2, RENAME_NOREPLACE) != 0)
		die("renameat2 RENAME_NOREPLACE");

	/* Exchange regular file f_nr (in root) with dir d2/sub_moved (in d2) */
	join_path(p1, sizeof(p1), mnt, "f_nr");
	join_path(p2, sizeof(p2), mnt, "d2/sub_moved");
	if (renameat2(AT_FDCWD, p1, AT_FDCWD, p2, RENAME_EXCHANGE) != 0)
		die("renameat2 RENAME_EXCHANGE");
	if (lstat(p1, &st) != 0 || !S_ISDIR(st.st_mode))
		die_msg("f_nr should be dir after EXCHANGE");
	if (lstat(p2, &st) != 0 || !S_ISREG(st.st_mode))
		die_msg("d2/sub_moved should be reg after EXCHANGE");

	/* RENAME_WHITEOUT needs no privilege. */
	create_empty(mnt, "wo_from", 0644);
	join_path(p1, sizeof(p1), mnt, "wo_from");
	join_path(p2, sizeof(p2), mnt, "d2/wo_to");
	if (renameat2(AT_FDCWD, p1, AT_FDCWD, p2, RENAME_WHITEOUT) != 0)
		die("renameat2 RENAME_WHITEOUT");
	if (lstat(p1, &st) != 0 || !S_ISCHR(st.st_mode) || st.st_rdev != 0)
		die_msg("RENAME_WHITEOUT left no whiteout");

	/* 7. setattr (chmod + utimensat) and fsync on file & directory */
	join_path(p1, sizeof(p1), mnt, "f1");
	if (chmod(p1, 0600) != 0)
		die("chmod f1");
	fd = open(p1, O_RDONLY);
	if (fd < 0)
		die("open f1 for fsync");
	if (fsync(fd) != 0)
		die("fsync(f1)");
	close(fd);

	join_path(p1, sizeof(p1), mnt, "d2");
	fd = open(p1, O_RDONLY | O_DIRECTORY);
	if (fd < 0)
		die("open d2 for fsync");
	if (fsync(fd) != 0)
		die("fsync(d2)");
	close(fd);

	/* Normalize mtime/atime bottom-up for exact cross-mount listing diff. */
	{
		static const char *const paths[] = {
			"d_sgid/kid",
			"d_sgid/sub_inh",
			"d2/a_hl",
			"d2/a_moved",
			"d2/sub_moved",
			"d2/wo_to",
			"wo_from",
			"f1",
			"f_nr",
			"fifo0",
			"sock0",
			"sym_short",
			"sym_dang",
			"sym_long",
			"d1",
			"d2",
			"d_sgid",
		};
		size_t i;

		for (i = 0; i < sizeof(paths) / sizeof(paths[0]); i++)
			set_fixed_time(mnt, paths[i]);
	}

	fd = open(mnt, O_RDONLY | O_DIRECTORY);
	if (fd < 0)
		die("open root for fsync");
	if (fsync(fd) != 0)
		die("fsync(root)");
	close(fd);

	printf("WORKLOAD-OK\n");
	fflush(stdout);
	return 0;
}

#define ACL_A	"system.posix_acl_access"
#define ACL_D	"system.posix_acl_default"

struct acl {
	uint32_t version;
	struct {
		uint16_t tag, perm;
		uint32_t id;
	} e[5];
};

/* u::@owner,u:1000:@named,g::@group,m::@mask,o::@other */
static struct acl make_acl(int owner, int named, int group, int mask, int other)
{
	const uint32_t none = 0xffffffff;
	struct acl a = { 2, { { 1, owner, none }, { 2, named, 1000 },
			      { 4, group, none }, { 16, mask, none },
			      { 32, other, none } } };

	return a;
}

static void drop_caches(void)
{
	int fd = open("/proc/sys/vm/drop_caches", O_WRONLY);

	sync();
	if (fd < 0 || write(fd, "2", 1) != 1)
		die("drop_caches");
	close(fd);
}

/* What is stored (@want NULL: nothing), first as it is cached, then as read. */
static void want_acl(const char *path, const char *name, const struct acl *want)
{
	char buf[512];
	int round;

	for (round = 0; round < 2; round++) {
		ssize_t n = getxattr(path, name, buf, sizeof(buf));

		if (want ? n != sizeof(*want) || memcmp(buf, want, n)
			 : n != -1 || errno != ENODATA) {
			fprintf(stderr, "%s of %s (round %d): %zd\n", name,
				path, round, n);
			die_msg("wrong ACL");
		}
		drop_caches();
	}
}

static void want_mode(const char *path, mode_t mode)
{
	struct stat st;

	if (lstat(path, &st) != 0 || (st.st_mode & 07777) != mode) {
		fprintf(stderr, "%s: mode %o, not %o\n", path,
			st.st_mode & 07777, mode);
		die_msg("wrong mode");
	}
}

/* Can user 1000 open @path for writing? */
static int named_user_writes(const char *path)
{
	int status, fd;
	pid_t pid = fork();

	if (pid == 0) {
		if (setgid(1000) || setuid(1000))
			_exit(9);
		fd = open(path, O_WRONLY);
		_exit(fd >= 0 ? 0 : errno == EACCES ? 1 : 9);
	}
	if (pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
	    WEXITSTATUS(status) > 1)
		die_msg("open as user 1000");
	return WEXITSTATUS(status) == 0;
}

static void do_attributes(const char *mnt)
{
	static const char *const names[] = { "user.a", "trusted.a", "security.a" };
	static unsigned char big[65536], back[65536];
	char dir[PATH_MAX], p[PATH_MAX], q[PATH_MAX];
	struct stat before, after;
	struct acl a, b;
	mode_t mask;
	size_t i;
	int fd;

	/* Extended attributes */
	create_empty(mnt, "attr", 0644);
	join_path(p, sizeof(p), mnt, "attr");
	for (i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
		if (setxattr(p, names[i], "v", 1, XATTR_REPLACE) != -1 ||
		    errno != ENODATA)
			die_msg("replaced an attribute that is not there");
		if (setxattr(p, names[i], "one", 3, XATTR_CREATE) != 0)
			die("setxattr");
		if (setxattr(p, names[i], "v", 1, XATTR_CREATE) != -1 ||
		    errno != EEXIST)
			die_msg("created an attribute twice");
		if (setxattr(p, names[i], "", 0, 0) != 0 ||
		    getxattr(p, names[i], back, 8) != 0)
			die("empty attribute");
		if (removexattr(p, names[i]) != 0)
			die("removexattr");
		if (removexattr(p, names[i]) != -1 || errno != ENODATA)
			die_msg("removed an attribute twice");
	}
	if (setxattr(p, "nex.a", "v", 1, 0) != -1 || errno != EPERM ||
	    removexattr(p, "nex.a") != -1 || errno != EPERM)
		die_msg("nex.* can be changed");
	if (setxattr(p, "system.a", "v", 1, 0) != -1 || errno != EOPNOTSUPP)
		die_msg("system.a can be set");
	for (i = 0; i < sizeof(big); i++)
		big[i] = i * 7 + (i >> 8);
	if (lstat(p, &before) != 0)
		die("lstat");
	usleep(20000);
	if (setxattr(p, "user.big", big, sizeof(big), 0) != 0)
		die("setxattr big");
	if (lstat(p, &after) != 0 ||
	    (before.st_ctim.tv_sec == after.st_ctim.tv_sec &&
	     before.st_ctim.tv_nsec == after.st_ctim.tv_nsec))
		die_msg("setxattr did not change ctime");
	drop_caches();
	if (getxattr(p, "user.big", back, sizeof(back)) != sizeof(big) ||
	    memcmp(big, back, sizeof(big)))
		die_msg("big attribute differs");

	/* An access ACL sets the mode, and chmod takes away what it grants */
	a = make_acl(6, 6, 4, 6, 0);
	if (setxattr(p, ACL_A, &a, sizeof(a), 0) != 0)
		die("set access ACL");
	want_mode(p, 0660);
	want_acl(p, ACL_A, &a);
	if (!named_user_writes(p))
		die_msg("the ACL does not let user 1000 write");
	if (chmod(p, 0600) != 0)
		die("chmod with ACL");
	want_mode(p, 0600);
	if (named_user_writes(p))
		die_msg("user 1000 writes after chmod 600");
	b = make_acl(6, 6, 4, 0, 0);
	want_acl(p, ACL_A, &b);
	if (named_user_writes(p))
		die_msg("user 1000 writes after chmod 600, read again");
	if (chown(p, 5, 5) != 0)
		die("chown with ACL");
	want_acl(p, ACL_A, &b);
	if (removexattr(p, ACL_A) != 0)
		die("remove access ACL");
	want_acl(p, ACL_A, NULL);
	want_mode(p, 0600);
	/* Three entries say no more than the mode. */
	a.e[1] = a.e[2];
	a.e[2] = a.e[4];
	if (setxattr(p, ACL_A, &a, sizeof(a) - 2 * sizeof(a.e[0]), 0) != 0)
		die("set short ACL");
	want_mode(p, 0640);
	want_acl(p, ACL_A, NULL);
	a = make_acl(7, 7, 5, 7, 0);
	if (setxattr(p, ACL_D, &a, sizeof(a), 0) != -1 || errno != EACCES)
		die_msg("a file took a default ACL");

	/* A default ACL goes to what is made in the directory, not the umask */
	join_path(dir, sizeof(dir), mnt, "acl_dir");
	if (mkdir(dir, 0755) != 0 || setxattr(dir, ACL_D, &a, sizeof(a), 0) != 0)
		die("set default ACL");
	want_acl(dir, ACL_D, &a);
	want_mode(dir, 0755);
	mask = umask(077);
	join_path(q, sizeof(q), dir, "f");
	fd = open(q, O_CREAT | O_EXCL | O_WRONLY, 0666);
	if (fd < 0)
		die("create with default ACL");
	close(fd);
	b = make_acl(6, 7, 5, 6, 0);
	want_mode(q, 0660);
	want_acl(q, ACL_A, &b);
	join_path(q, sizeof(q), dir, "fifo");
	if (mkfifo(q, 0600) != 0)
		die("mkfifo with default ACL");
	b = make_acl(6, 7, 5, 0, 0);
	want_mode(q, 0600);
	want_acl(q, ACL_A, &b);
	join_path(q, sizeof(q), dir, "d");
	if (mkdir(q, 0777) != 0)
		die("mkdir with default ACL");
	want_mode(q, 0770);
	want_acl(q, ACL_A, &a);
	want_acl(q, ACL_D, &a);
	join_path(q, sizeof(q), dir, "l");
	if (symlink("f", q) != 0)
		die("symlink with default ACL");
	want_mode(q, 0777);
	if (removexattr(dir, ACL_D) != 0)
		die("remove default ACL");
	want_acl(dir, ACL_D, NULL);
	join_path(q, sizeof(q), dir, "g");
	fd = open(q, O_CREAT | O_EXCL | O_WRONLY, 0666);
	if (fd < 0)
		die("create without default ACL");
	close(fd);
	want_mode(q, 0600);
	want_acl(q, ACL_A, NULL);
	umask(mask);
	{
		const char *attr = NULL;

		if (access("/sys/fs/selinux/enforce", F_OK) == 0)
			attr = "security.selinux";
		else if (access("/sys/fs/smackfs/access", F_OK) == 0)
			attr = "security.SMACK64";
		if (attr) {
			static const char *const names[] = {
				"sec_f", "sec_d", "sec_l", "sec_p",
			};
			char vbuf[256];
			int round;

			create_empty(mnt, "sec_f", 0644);
			join_path(p, sizeof(p), mnt, "sec_d");
			if (mkdir(p, 0755) != 0)
				die("mkdir sec_d");
			join_path(p, sizeof(p), mnt, "sec_l");
			if (symlink("sec_f", p) != 0)
				die("symlink sec_l");
			join_path(p, sizeof(p), mnt, "sec_p");
			if (mkfifo(p, 0644) != 0)
				die("mkfifo sec_p");
			for (round = 0; round < 2; round++) {
				for (i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
					join_path(p, sizeof(p), mnt, names[i]);
					if (lgetxattr(p, attr, vbuf, sizeof(vbuf)) <= 0)
						die_msg("new inode missing security label");
				}
				drop_caches();
			}
			for (i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
				join_path(p, sizeof(p), mnt, names[i]);
				if (i == 1 ? rmdir(p) : unlink(p))
					die("cleanup sec_*");
			}
			printf("SECURITY-LABEL-OK attr=%s\n", attr);
		}
	}
	printf("ATTRIBUTES-OK\n");
}

static void link_fd(int fd, const char *to, int want)
{
	char from[64];
	int ret;

	snprintf(from, sizeof(from), "/proc/self/fd/%d", fd);
	ret = linkat(AT_FDCWD, from, AT_FDCWD, to, AT_SYMLINK_FOLLOW);
	if ((ret ? errno : 0) != want)
		die("linkat of an unnamed file");
}

/* O_TMPFILE: files without a name, and one that gets its name later. */
static void do_unnamed(const char *mnt)
{
	const struct timespec set[2] = { { 1111, 1 }, { 2222, 2 } };
	char dir[PATH_MAX], p[PATH_MAX], q[PATH_MAX], buf[10000], got[10001];
	struct stat st;
	char *map;
	int fd, i;

	memset(buf, 0x5b, sizeof(buf));
	join_path(dir, sizeof(dir), mnt, "unnamed");
	if (mkdir(dir, 0755) || chown(dir, 0, 2222) || chmod(dir, 02755))
		die("mkdir unnamed");
	join_path(p, sizeof(p), dir, "name");
	join_path(q, sizeof(q), dir, "second");

	/* One that nobody names. */
	fd = open(dir, O_TMPFILE | O_RDWR, 0640);
	if (fd < 0)
		die("O_TMPFILE");
	if (write(fd, buf, sizeof(buf)) != sizeof(buf) || fsync(fd))
		die("write to an unnamed file");
	if (fstat(fd, &st) || st.st_nlink != 0 || st.st_gid != 2222 ||
	    st.st_mode != (S_IFREG | 0640) || st.st_size != sizeof(buf))
		die_msg("fstat of an unnamed file");
	close(fd);
	if (rmdir(dir) || mkdir(dir, 0755))
		die("an unnamed file is in its directory");

	/* One that is never to get a name. */
	fd = open(dir, O_TMPFILE | O_EXCL | O_WRONLY, 0600);
	if (fd < 0)
		die("O_TMPFILE | O_EXCL");
	link_fd(fd, p, ENOENT);
	close(fd);

	/* One that is written, partly through a mapping, and then named. */
	for (i = 0; i < 2; i++) {
		fd = open(dir, O_TMPFILE | O_RDWR, 0600);
		if (fd < 0)
			die("O_TMPFILE");
		if (write(fd, buf, sizeof(buf)) != sizeof(buf))
			die("write to an unnamed file");
		if (i && fsync(fd))
			die("fsync of an unnamed file");
		map = mmap(NULL, sizeof(buf), PROT_READ | PROT_WRITE,
			   MAP_SHARED, fd, 0);
		if (map == MAP_FAILED)
			die("mmap of an unnamed file");
		map[5000] = 1;
		munmap(map, sizeof(buf));
		if (futimens(fd, set))
			die("futimens of an unnamed file");
		link_fd(fd, p, 0);
		link_fd(fd, p, EEXIST);
		if (link(p, q))
			die("second name");
		close(fd);
		drop_caches();
		if (lstat(p, &st) || st.st_nlink != 2 ||
		    st.st_mode != (S_IFREG | 0600) ||
		    st.st_mtim.tv_sec != 2222 || st.st_mtim.tv_nsec != 2)
			die_msg("stat of a file that was unnamed");
		fd = open(q, O_RDONLY);
		if (fd < 0 || read(fd, got, sizeof(got)) != sizeof(buf))
			die("read of a file that was unnamed");
		if (got[5000] != 1 || memcmp(got, buf, 5000) ||
		    memcmp(got + 5001, buf + 5001, sizeof(buf) - 5001))
			die_msg("data of a file that was unnamed");
		if (unlink(p) || unlink(q))
			die("unlink of a file that was unnamed");
		/* A deleted file gets no name again. */
		link_fd(fd, p, ENOENT);
		close(fd);
	}
	if (rmdir(dir))
		die("rmdir unnamed");
}

/* RENAME_WHITEOUT, for overlayfs. */
static void do_whiteout(const char *mnt)
{
	char a[PATH_MAX], b[PATH_MAX], d[PATH_MAX], c[PATH_MAX];
	struct stat was, st;
	int i;

	join_path(a, sizeof(a), mnt, "wo_a");
	join_path(b, sizeof(b), mnt, "wo_b");
	join_path(d, sizeof(d), mnt, "wo_d");
	join_path(c, sizeof(c), d, "c");
	create_empty(mnt, "wo_a", 0644);
	if (lstat(a, &was) || mkdir(d, 0755))
		die("mkdir wo_d");
	create_empty(d, "c", 0644);
	/* To a new name, then over a file in another directory. */
	for (i = 0; i < 2; i++) {
		const char *from = i ? b : a, *to = i ? c : b;

		if (renameat2(AT_FDCWD, from, AT_FDCWD, to, RENAME_WHITEOUT))
			die("RENAME_WHITEOUT");
		if (lstat(to, &st) || st.st_ino != was.st_ino)
			die_msg("RENAME_WHITEOUT did not move the file");
		if (i)
			drop_caches();
		if (lstat(from, &st) || !S_ISCHR(st.st_mode) || st.st_rdev ||
		    st.st_nlink != 1)
			die_msg("RENAME_WHITEOUT left no whiteout");
	}
	if (!renameat2(AT_FDCWD, c, AT_FDCWD, a,
		       RENAME_WHITEOUT | RENAME_NOREPLACE) || errno != EEXIST)
		die_msg("RENAME_WHITEOUT | RENAME_NOREPLACE replaced a file");
	if (!renameat2(AT_FDCWD, c, AT_FDCWD, a,
		       RENAME_WHITEOUT | RENAME_EXCHANGE) || errno != EINVAL)
		die_msg("RENAME_WHITEOUT | RENAME_EXCHANGE");
	if (unlink(a) || unlink(b) || unlink(c) || rmdir(d))
		die("unlink of a whiteout");
}

static int do_priv(const char *mnt)
{
	char p1[PATH_MAX], p2[PATH_MAX];
	struct stat st;
	struct statfs sfs;
	void *map;
	int fd, dfd, status;
	pid_t pid;

	umask(0);

	/* 1. statfs must not report ST_RDONLY on RW mount */
	if (statfs(mnt, &sfs) != 0)
		die("statfs");
	if ((unsigned long long)sfs.f_type != NXFS_MAGIC_VAL)
		die_msg("statfs wrong f_type");
	if (sfs.f_flags & ST_RDONLY)
		die_msg("statfs reported ST_RDONLY on RW mount");

	/* 2. File data works (run-rw-data.sh); later phases stay refused */
	join_path(p1, sizeof(p1), mnt, "refuse_data");
	fd = open(p1, O_CREAT | O_EXCL | O_RDWR, 0644);
	if (fd < 0)
		die("create refuse_data");
	if (write(fd, "x", 1) != 1)
		die("write");
	if (ftruncate(fd, 16) != 0)
		die("ftruncate");
	if (truncate(p1, 12) != 0)
		die("truncate");
	map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (map == MAP_FAILED)
		die("mmap(PROT_WRITE|MAP_SHARED)");
	if (munmap(map, 4096) != 0)
		die("munmap");
	if (fallocate(fd, 0, 0, 4096) != 0)
		die("fallocate");
	close(fd);
	do_attributes(mnt);

	do_unnamed(mnt);
	do_whiteout(mnt);

	/* 3. Privileged mknod (chr & blk), chown, and cross-GID S_ISGID */
	join_path(p1, sizeof(p1), mnt, "dev_chr");
	if (mknod(p1, S_IFCHR | 0660, makedev(1, 3)) != 0)
		die("mknod chr");
	if (lstat(p1, &st) != 0 || !S_ISCHR(st.st_mode) ||
	    st.st_rdev != makedev(1, 3))
		die_msg("mknod chr stat mismatch");

	join_path(p1, sizeof(p1), mnt, "dev_blk");
	if (mknod(p1, S_IFBLK | 0600, makedev(8, 1)) != 0)
		die("mknod blk");
	if (lstat(p1, &st) != 0 || !S_ISBLK(st.st_mode) ||
	    st.st_rdev != makedev(8, 1))
		die_msg("mknod blk stat mismatch");

	join_path(p1, sizeof(p1), mnt, "owned");
	create_empty(mnt, "owned", 0640);
	if (chown(p1, 1234, 5678) != 0)
		die("chown owned");
	if (lstat(p1, &st) != 0 || st.st_uid != 1234 || st.st_gid != 5678)
		die_msg("chown stat mismatch");

	join_path(p1, sizeof(p1), mnt, "sgid_priv");
	if (mkdir(p1, 0750) != 0)
		die("mkdir sgid_priv");
	if (chown(p1, 1000, 2222) != 0)
		die("chown sgid_priv");
	if (chmod(p1, 02750) != 0)
		die("chmod sgid_priv");
	create_empty(mnt, "sgid_priv/f", 0644);
	join_path(p2, sizeof(p2), mnt, "sgid_priv/f");
	if (lstat(p2, &st) != 0 || st.st_gid != 2222)
		die_msg("sgid_priv/f did not inherit gid 2222");
	join_path(p2, sizeof(p2), mnt, "sgid_priv/d");
	if (mkdir(p2, 0755) != 0)
		die("mkdir sgid_priv/d");
	if (lstat(p2, &st) != 0 || st.st_gid != 2222 || !(st.st_mode & S_ISGID))
		die_msg("sgid_priv/d did not inherit gid 2222 + S_ISGID");

	/* 4. Open-unlinked file and directory across close */
	join_path(p1, sizeof(p1), mnt, "orph_f");
	fd = open(p1, O_CREAT | O_EXCL | O_RDWR, 0644);
	if (fd < 0)
		die("create orph_f");
	if (unlink(p1) != 0)
		die("unlink orph_f");
	if (fstat(fd, &st) != 0 || st.st_nlink != 0)
		die_msg("open-unlinked fstat failed or nlink != 0");
	if (lstat(p1, &st) == 0 || errno != ENOENT)
		die_msg("unlinked orph_f still visible by path");

	join_path(p2, sizeof(p2), mnt, "orph_d");
	if (mkdir(p2, 0755) != 0)
		die("mkdir orph_d");
	dfd = open(p2, O_RDONLY | O_DIRECTORY);
	if (dfd < 0)
		die("open orph_d");
	if (rmdir(p2) != 0)
		die("rmdir orph_d");
	if (fstat(dfd, &st) != 0 || st.st_nlink != 0)
		die_msg("open-unlinked dir fstat failed or nlink != 0");

	/* Commit while open, then close -> evict_inode releases & reclaims */
	if (fsync(fd) != 0)
		die("fsync open-unlinked fd");
	close(fd);
	close(dfd);
	usleep(500000);

	/* 5. FIFREEZE / FITHAW */
	dfd = open(mnt, O_RDONLY | O_DIRECTORY);
	if (dfd < 0)
		die("open mnt for freeze");
	if (ioctl(dfd, FIFREEZE, 0) != 0)
		die("FIFREEZE");

	join_path(p1, sizeof(p1), mnt, "after_thaw");
	pid = fork();
	if (pid < 0)
		die("fork");
	if (pid == 0) {
		if (mkdir(p1, 0755) != 0)
			_exit(2);
		_exit(0);
	}
	usleep(200000);
	if (waitpid(pid, &status, WNOHANG) != 0) {
		(void)ioctl(dfd, FITHAW, 0);
		die_msg("mkdir completed while filesystem was frozen");
	}
	if (ioctl(dfd, FITHAW, 0) != 0)
		die("FITHAW");
	if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
	    WEXITSTATUS(status) != 0)
		die_msg("blocked mkdir child failed after FITHAW");
	if (lstat(p1, &st) != 0 || !S_ISDIR(st.st_mode))
		die_msg("after_thaw missing after FITHAW");
	close(dfd);

	printf("PRIV-OK\n");
	fflush(stdout);
	return 0;
}

static int do_orphan_crash(const char *mnt)
{
	char p1[PATH_MAX], p2[PATH_MAX];
	struct stat st;
	int fd, dfd, rfd, tfd;

	join_path(p1, sizeof(p1), mnt, "orph_crash_f");
	fd = open(p1, O_CREAT | O_EXCL | O_RDWR, 0644);
	if (fd < 0)
		die("create orph_crash_f");
	if (unlink(p1) != 0)
		die("unlink orph_crash_f");
	if (fstat(fd, &st) != 0 || st.st_nlink != 0)
		die_msg("orph_crash_f fstat failed");

	join_path(p2, sizeof(p2), mnt, "orph_crash_d");
	if (mkdir(p2, 0755) != 0)
		die("mkdir orph_crash_d");
	dfd = open(p2, O_RDONLY | O_DIRECTORY);
	if (dfd < 0)
		die("open orph_crash_d");
	if (rmdir(p2) != 0)
		die("rmdir orph_crash_d");
	if (fstat(dfd, &st) != 0 || st.st_nlink != 0)
		die_msg("orph_crash_d fstat failed");

	tfd = open(mnt, O_TMPFILE | O_RDWR, 0600);
	if (tfd < 0 || write(tfd, p1, sizeof(p1)) != sizeof(p1) || fsync(tfd))
		die("unnamed file");

	rfd = open(mnt, O_RDONLY | O_DIRECTORY);
	if (rfd < 0)
		die("open root");
	if (fsync(rfd) != 0)
		die("fsync root");
	close(rfd);

	/* Keep all of them open until host sends hard QEMU power-cut. */
	printf("ORPHAN-FSYNC-OK\n");
	fflush(stdout);
	sleep(60);
	close(fd);
	close(dfd);
	close(tfd);
	return 0;
}

static uint64_t rng_next(uint64_t *state)
{
	uint64_t x = *state;

	x ^= x << 13;
	x ^= x >> 7;
	x ^= x << 17;
	*state = x;
	return x;
}

static int do_fuzz(const char *mnt, uint64_t seed)
{
	char base[PATH_MAX], scratch[PATH_MAX], p1[PATH_MAX], p2[PATH_MAX];
	uint64_t st = seed ? seed : 0x9e3779b97f4a7c15ULL;
	int dfd, seq;

	umask(0);
	join_path(base, sizeof(base), mnt, "fuzz");
	(void)mkdir(base, 0755);
	join_path(scratch, sizeof(scratch), base, "scratch");
	(void)mkdir(scratch, 0755);

	dfd = open(base, O_RDONLY | O_DIRECTORY);
	if (dfd < 0)
		die("open fuzz dir");
	if (fsync(dfd) != 0)
		die("initial fsync");

	printf("FUZZ-START seed=%llu\n", (unsigned long long)seed);
	fflush(stdout);

	for (seq = 1; seq <= 2000; seq++) {
		int op;
		char name[64];

		/* Chaotic uncommitted scratch metadata mutations */
		for (op = 0; op < 8; op++) {
			unsigned int slot = (unsigned int)(rng_next(&st) % 24);
			unsigned int slot2 = (unsigned int)(rng_next(&st) % 24);
			unsigned int kind = (unsigned int)(rng_next(&st) % 8);

			snprintf(p1, sizeof(p1), "%s/s%u", scratch, slot);
			snprintf(p2, sizeof(p2), "%s/s%u", scratch, slot2);
			switch (kind) {
			case 0: {
				int f = open(p1, O_CREAT | O_EXCL | O_RDWR,
					     0644);
				if (f >= 0)
					close(f);
				break;
			}
			case 1:
				(void)mkdir(p1, 0755);
				break;
			case 2:
				(void)symlink("target", p1);
				break;
			case 3:
				(void)link(p1, p2);
				break;
			case 4:
				(void)rename(p1, p2);
				break;
			case 5:
				(void)renameat2(AT_FDCWD, p1, AT_FDCWD, p2,
						RENAME_EXCHANGE);
				break;
			case 6:
				(void)chmod(p1, 0600 | (slot & 077));
				break;
			default:
				if (unlink(p1) != 0)
					(void)rmdir(p1);
				break;
			}
		}

		/* Durable fsync checkpoint: cp_<seq> + ln_<seq> */
		snprintf(name, sizeof(name), "cp_%d", seq);
		join_path(p1, sizeof(p1), base, name);
		{
			int f = open(p1, O_CREAT | O_EXCL | O_RDWR,
				     (mode_t)(0600 | (seq & 077)));
			if (f < 0)
				die("fuzz create cp");
			if (fchown(f, (uid_t)(1000 + seq),
				   (gid_t)(2000 + seq)) != 0)
				die("fuzz fchown cp");
			close(f);
		}
		snprintf(p2, sizeof(p2), "%s/ln_%d", base, seq);
		if (symlink(name, p2) != 0)
			die("fuzz symlink ln");

		if (fsync(dfd) != 0)
			die("fuzz fsync");
		printf("FSYNC-OK seq=%d\n", seq);
		fflush(stdout);
	}
	close(dfd);
	printf("FUZZ-DONE\n");
	fflush(stdout);
	return 0;
}

static int do_verify_fuzz(const char *mnt, int max_seq)
{
	char base[PATH_MAX], p[PATH_MAX], want[64], got[128];
	struct stat st;
	int seq;

	join_path(base, sizeof(base), mnt, "fuzz");
	for (seq = 1; seq <= max_seq; seq++) {
		ssize_t n;

		snprintf(want, sizeof(want), "cp_%d", seq);
		join_path(p, sizeof(p), base, want);
		if (lstat(p, &st) != 0) {
			fprintf(stderr, "FAIL: missing fsynced %s (errno=%d)\n",
				p, errno);
			return 1;
		}
		if (!S_ISREG(st.st_mode) ||
		    (st.st_mode & 0777) != (mode_t)(0600 | (seq & 077)) ||
		    st.st_uid != (uid_t)(1000 + seq) ||
		    st.st_gid != (gid_t)(2000 + seq)) {
			fprintf(stderr, "FAIL: bad attrs on %s\n", p);
			return 1;
		}
		snprintf(p, sizeof(p), "%s/ln_%d", base, seq);
		n = readlink(p, got, sizeof(got) - 1);
		if (n < 0) {
			fprintf(stderr, "FAIL: missing fsynced %s (errno=%d)\n",
				p, errno);
			return 1;
		}
		got[n] = '\0';
		if (strcmp(got, want) != 0) {
			fprintf(stderr, "FAIL: symlink %s -> %s want %s\n",
				p, got, want);
			return 1;
		}
	}
	printf("VERIFY-FUZZ-OK count=%d\n", max_seq);
	fflush(stdout);
	return 0;
}

static void write_sysfs_u32(const char *path, unsigned int val)
{
	char buf[32];
	int fd, len;

	fd = open(path, O_WRONLY);
	if (fd < 0)
		die(path);
	len = snprintf(buf, sizeof(buf), "%u\n", val);
	if (write(fd, buf, (size_t)len) != len)
		die("write sysfs");
	close(fd);
}

static int do_abort_test(const char *mnt, const char *mode)
{
	const char *param_path;
	char p_keep[PATH_MAX], p_kdir[PATH_MAX], p_ksym[PATH_MAX];
	char p_lost[PATH_MAX], p_ldir[PATH_MAX], p_after[PATH_MAX];
	char rl[64];
	struct stat st;
	DIR *d;
	struct dirent *de;
	bool saw_keep = false, saw_lost = false;
	int keep_fd, root_fd;
	ssize_t n;

	if (strcmp(mode, "write") == 0)
		param_path = "/sys/module/nxfs/parameters/fail_write_after";
	else if (strcmp(mode, "flush") == 0)
		param_path = "/sys/module/nxfs/parameters/fail_flush_after";
	else
		die_msg("abort-test mode must be write or flush");

	/* Durable baseline before fault injection */
	create_empty(mnt, "keep_file", 0644);
	join_path(p_keep, sizeof(p_keep), mnt, "keep_file");
	join_path(p_kdir, sizeof(p_kdir), mnt, "keep_dir");
	if (mkdir(p_kdir, 0755) != 0)
		die("mkdir keep_dir");
	join_path(p_ksym, sizeof(p_ksym), mnt, "keep_sym");
	if (symlink("keep_file", p_ksym) != 0)
		die("symlink keep_sym");

	keep_fd = open(p_keep, O_RDONLY);
	if (keep_fd < 0)
		die("open keep_file");
	root_fd = open(mnt, O_RDONLY | O_DIRECTORY);
	if (root_fd < 0)
		die("open root");
	if (fsync(keep_fd) != 0)
		die("baseline fsync");

	/* Uncommitted mutations in the open batch */
	create_empty(mnt, "lost_file", 0644);
	join_path(p_lost, sizeof(p_lost), mnt, "lost_file");
	join_path(p_ldir, sizeof(p_ldir), mnt, "lost_dir");
	if (mkdir(p_ldir, 0755) != 0)
		die("mkdir lost_dir");

	/* Arm fault injection and trigger commit via fsync */
	write_sysfs_u32(param_path, 1);
	if (fsync(keep_fd) == 0 || errno != EIO) {
		write_sysfs_u32(param_path, 0);
		die_msg("fsync under injected error did not return EIO");
	}
	/* Clear fault injection; mount must remain permanently aborted */
	write_sysfs_u32(param_path, 0);

	/* Sticky -EIO on repeated fsync and syncfs */
	if (fsync(keep_fd) == 0 || errno != EIO)
		die_msg("second fsync(keep_fd) after abort did not return EIO");
	if (fsync(root_fd) == 0 || errno != EIO)
		die_msg("fsync(root_fd) after abort did not return EIO");
	if (syncfs(root_fd) == 0 || errno != EIO)
		die_msg("syncfs(root_fd) after abort did not return EIO");

	/* Every mutation must fail with EROFS or EIO */
	join_path(p_after, sizeof(p_after), mnt, "after_abort");
	if (open(p_after, O_CREAT | O_WRONLY, 0644) >= 0 ||
	    (errno != EROFS && errno != EIO))
		die_msg("create after abort did not fail with EROFS/EIO");
	if (mkdir(p_after, 0755) == 0 || (errno != EROFS && errno != EIO))
		die_msg("mkdir after abort did not fail with EROFS/EIO");
	if (unlink(p_keep) == 0 || (errno != EROFS && errno != EIO))
		die_msg("unlink after abort did not fail with EROFS/EIO");

	/* remount,rw must be refused after abort */
	if (mount(NULL, mnt, NULL, MS_REMOUNT, NULL) == 0)
		die_msg("remount,rw succeeded after abort");

	/* Reads must continue serving the last committed state */
	if (lstat(p_keep, &st) != 0 || !S_ISREG(st.st_mode))
		die("lstat keep_file after abort");
	if (lstat(p_kdir, &st) != 0 || !S_ISDIR(st.st_mode))
		die("lstat keep_dir after abort");
	n = readlink(p_ksym, rl, sizeof(rl) - 1);
	if (n != 9 || memcmp(rl, "keep_file", 9) != 0)
		die_msg("readlink keep_sym failed after abort");
	if (lstat(p_lost, &st) == 0 || errno != ENOENT)
		die_msg("lost_file should not be visible after abort");

	d = opendir(mnt);
	if (!d)
		die("opendir after abort");
	while ((de = readdir(d)) != NULL) {
		if (strcmp(de->d_name, "keep_file") == 0)
			saw_keep = true;
		if (strcmp(de->d_name, "lost_file") == 0)
			saw_lost = true;
	}
	closedir(d);
	if (!saw_keep || saw_lost)
		die_msg("readdir after abort inconsistent");

	close(keep_fd);
	close(root_fd);
	/* The kernel's own message may come late and split this line. */
	usleep(500000);
	printf("\nABORT-OK mode=%s\n", mode);
	fflush(stdout);
	return 0;
}

int main(int argc, char **argv)
{
	if (argc < 2)
		die_msg("missing subcommand");
	if (strcmp(argv[1], "mount-rw") == 0 && argc >= 4)
		return do_mount_rw(argv[2], argv[3], argc >= 5 ? argv[4] : "");
	if (strcmp(argv[1], "mount-bare") == 0 && argc == 4)
		return do_mount_bare(argv[2], argv[3]);
	if (strcmp(argv[1], "workload") == 0 && (argc == 3 || argc == 5)) {
		if (argc == 5)
			return do_workload(argv[2], 1,
					   (uid_t)strtoul(argv[3], NULL, 10),
					   (gid_t)strtoul(argv[4], NULL, 10));
		return do_workload(argv[2], 0, 0, 0);
	}
	if (strcmp(argv[1], "priv") == 0 && argc == 3)
		return do_priv(argv[2]);
	if (strcmp(argv[1], "orphan-crash") == 0 && argc == 3)
		return do_orphan_crash(argv[2]);
	if (strcmp(argv[1], "fuzz") == 0 && argc == 4)
		return do_fuzz(argv[2], strtoull(argv[3], NULL, 10));
	if (strcmp(argv[1], "verify-fuzz") == 0 && argc == 4)
		return do_verify_fuzz(argv[2], atoi(argv[3]));
	if (strcmp(argv[1], "abort-test") == 0 && argc == 4)
		return do_abort_test(argv[2], argv[3]);
	die_msg("unknown subcommand or argument count");
	return 1;
}
