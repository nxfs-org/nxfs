/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static VM and host helper for NXFS POSIX ACL enforcement and statx() parity.
 *
 * Usage:
 *   vm-statx-acl-check mount <dev> <mnt>
 *   vm-statx-acl-check umount <mnt>
 *   vm-statx-acl-check statx <root> [display-prefix]
 *   vm-statx-acl-check statx-mask-check <root>
 *   vm-statx-acl-check acl-matrix <root> <targets-tsv> <personas-tsv>
 *   vm-statx-acl-check acl-matrix-current <root> <targets-tsv> <persona-name>
 *   vm-statx-acl-check default-acl-check <root> <expected-default-acl-tsv>
 */
#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <inttypes.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>

#ifndef EUCLEAN
#define EUCLEAN 117
#endif

#ifndef STATX_BASIC_STATS
#define STATX_BASIC_STATS 0x000007ffU
#endif

#ifndef STATX_BTIME
#define STATX_BTIME 0x00000800U
#endif

#ifndef STATX_ATTR_COMPRESSED
#define STATX_ATTR_COMPRESSED 0x00000004ULL
#endif

struct str_vec {
	char **items;
	size_t len;
	size_t cap;
};

static const char *errno_name(int e)
{
	switch (e) {
	case EUCLEAN:
		return "EUCLEAN";
	case EIO:
		return "EIO";
	case EINVAL:
		return "EINVAL";
	case ENOENT:
		return "ENOENT";
	case ENOMEM:
		return "ENOMEM";
	case EROFS:
		return "EROFS";
	case ERANGE:
		return "ERANGE";
	case ENODATA:
		return "ENODATA";
	case EOPNOTSUPP:
		return "EOPNOTSUPP";
	case EPERM:
		return "EPERM";
	case EACCES:
		return "EACCES";
	case ENOTDIR:
		return "ENOTDIR";
	case EISDIR:
		return "EISDIR";
	case ENOEXEC:
		return "ENOEXEC";
	case EBUSY:
		return "EBUSY";
	default:
		return "OTHER";
	}
}

static bool str_vec_push(struct str_vec *v, char *s)
{
	if (v->len == v->cap) {
		size_t ncap = v->cap ? v->cap * 2 : 64;
		char **nitems = realloc(v->items, ncap * sizeof(*nitems));

		if (!nitems)
			return false;
		v->items = nitems;
		v->cap = ncap;
	}
	v->items[v->len++] = s;
	return true;
}

static void str_vec_free(struct str_vec *v, bool free_items)
{
	size_t i;

	if (free_items) {
		for (i = 0; i < v->len; i++)
			free(v->items[i]);
	}
	free(v->items);
	v->items = NULL;
	v->len = 0;
	v->cap = 0;
}

static int cmp_strptr(const void *a, const void *b)
{
	const char *const *sa = a;
	const char *const *sb = b;

	return strcmp(*sa, *sb);
}

static bool collect_paths_rec(const char *path, struct str_vec *out, int depth)
{
	struct stat st;
	char *dup;

	if (depth > 64) {
		fprintf(stderr, "WALK-ERR max depth exceeded at %s\n", path);
		return false;
	}
	if (lstat(path, &st) != 0) {
		fprintf(stderr, "WALK-ERR op=lstat path=%s errno=%d name=%s\n",
			path, errno, errno_name(errno));
		return false;
	}
	dup = strdup(path);
	if (!dup || !str_vec_push(out, dup)) {
		free(dup);
		fprintf(stderr, "WALK-ERR out of memory\n");
		return false;
	}
	if (S_ISDIR(st.st_mode)) {
		DIR *d = opendir(path);
		size_t plen = strlen(path);

		if (!d) {
			fprintf(stderr, "WALK-ERR op=opendir path=%s errno=%d name=%s\n",
				path, errno, errno_name(errno));
			return false;
		}
		for (;;) {
			struct dirent *de;
			size_t nlen;
			char *child;

			errno = 0;
			de = readdir(d);
			if (!de) {
				if (errno != 0) {
					fprintf(stderr, "WALK-ERR op=readdir path=%s errno=%d name=%s\n",
						path, errno, errno_name(errno));
					closedir(d);
					return false;
				}
				break;
			}
			if (strcmp(de->d_name, ".") == 0 ||
			    strcmp(de->d_name, "..") == 0)
				continue;
			nlen = strlen(de->d_name);
			child = malloc(plen + 1 + nlen + 1);
			if (!child) {
				closedir(d);
				fprintf(stderr, "WALK-ERR out of memory\n");
				return false;
			}
			memcpy(child, path, plen);
			if (plen > 0 && path[plen - 1] == '/') {
				memcpy(child + plen, de->d_name, nlen + 1);
			} else {
				child[plen] = '/';
				memcpy(child + plen + 1, de->d_name, nlen + 1);
			}
			if (!collect_paths_rec(child, out, depth + 1)) {
				free(child);
				closedir(d);
				return false;
			}
			free(child);
		}
		closedir(d);
	}
	return true;
}

static bool collect_sorted_paths(const char *root, struct str_vec *out)
{
	memset(out, 0, sizeof(*out));
	if (!collect_paths_rec(root, out, 0)) {
		str_vec_free(out, true);
		return false;
	}
	if (out->len > 1)
		qsort(out->items, out->len, sizeof(*out->items), cmp_strptr);
	return true;
}

/* Matches quote_path() in examples/acl_statx_fixtures.rs byte-for-byte. */
static void print_quoted(const char *s)
{
	const unsigned char *p = (const unsigned char *)s;

	for (; *p != '\0'; p++) {
		if (*p == '\\')
			fputs("\\\\", stdout);
		else if (*p < 0x20 || *p >= 0x7f)
			printf("\\%03o", (unsigned int)*p);
		else
			putchar((int)*p);
	}
}

static void print_display_path(const char *path, const char *root,
			       const char *display_prefix)
{
	if (display_prefix) {
		size_t rlen = strlen(root);

		if (strncmp(path, root, rlen) == 0 &&
		    (path[rlen] == '\0' || path[rlen] == '/')) {
			print_quoted(display_prefix);
			print_quoted(path + rlen);
			return;
		}
	}
	print_quoted(path);
}

static int do_mount(const char *dev, const char *mnt)
{
	if (mount(dev, mnt, "nxfs", MS_RDONLY, NULL) != 0) {
		int e = errno;

		printf("MOUNT-FAIL errno=%d name=%s\n", e, errno_name(e));
		fflush(stdout);
		return 2;
	}
	printf("MOUNT-OK\n");
	fflush(stdout);
	return 0;
}

static int do_umount(const char *mnt)
{
	if (umount(mnt) != 0) {
		int e = errno;

		printf("UMOUNT-FAIL errno=%d name=%s\n", e, errno_name(e));
		fflush(stdout);
		return 3;
	}
	printf("UMOUNT-OK\n");
	fflush(stdout);
	return 0;
}

static int do_statx(const char *root, const char *display_prefix)
{
	struct str_vec paths;
	size_t i;

	if (!collect_sorted_paths(root, &paths))
		return 1;

	for (i = 0; i < paths.len; i++) {
		const char *path = paths.items[i];
		struct statx stx;
		int btime_present;
		int comp_attr;
		int comp_mask;
		int basic_ok;

		memset(&stx, 0, sizeof(stx));
		if (statx(AT_FDCWD, path, AT_SYMLINK_NOFOLLOW,
			  STATX_BASIC_STATS | STATX_BTIME, &stx) != 0) {
			fprintf(stderr, "STATX-ERR path=%s errno=%d name=%s\n",
				path, errno, errno_name(errno));
			str_vec_free(&paths, true);
			return 1;
		}

		btime_present = (stx.stx_mask & STATX_BTIME) ? 1 : 0;
		comp_attr = ((uint64_t)stx.stx_attributes & STATX_ATTR_COMPRESSED) ? 1 : 0;
		comp_mask = ((uint64_t)stx.stx_attributes_mask & STATX_ATTR_COMPRESSED) ? 1 : 0;
		basic_ok = ((stx.stx_mask & STATX_BASIC_STATS) == STATX_BASIC_STATS) ? 1 : 0;

		print_display_path(path, root, display_prefix);
		printf("\t%" PRIu64 "\t%07o\t%" PRIu32 "\t%" PRIu32 "\t%" PRIu32
		       "\t%" PRIu64 "\t%" PRIu64 "\t%" PRIu32
		       "\t%" PRId64 ".%" PRIu32
		       "\t%" PRId64 ".%" PRIu32
		       "\t%" PRId64 ".%" PRIu32
		       "\t%" PRId64 ".%" PRIu32
		       "\t%" PRIu32 ":%" PRIu32
		       "\t%d\tbtime=%d,comp_mask=%d,basic_mask=%d\n",
		       (uint64_t)stx.stx_ino,
		       (unsigned int)stx.stx_mode,
		       (uint32_t)stx.stx_nlink,
		       (uint32_t)stx.stx_uid,
		       (uint32_t)stx.stx_gid,
		       (uint64_t)stx.stx_size,
		       (uint64_t)stx.stx_blocks,
		       (uint32_t)stx.stx_blksize,
		       (int64_t)stx.stx_atime.tv_sec, (uint32_t)stx.stx_atime.tv_nsec,
		       (int64_t)stx.stx_mtime.tv_sec, (uint32_t)stx.stx_mtime.tv_nsec,
		       (int64_t)stx.stx_ctime.tv_sec, (uint32_t)stx.stx_ctime.tv_nsec,
		       (int64_t)stx.stx_btime.tv_sec, (uint32_t)stx.stx_btime.tv_nsec,
		       (uint32_t)stx.stx_rdev_major, (uint32_t)stx.stx_rdev_minor,
		       comp_attr,
		       btime_present, comp_mask, basic_ok);
	}

	fflush(stdout);
	str_vec_free(&paths, true);
	return 0;
}

static int do_statx_mask_check(const char *root)
{
	struct str_vec paths;
	size_t i;
	bool saw_dir = false;
	bool saw_reg = false;
	bool saw_sym = false;
	bool saw_special = false;
	uint64_t checked = 0;
	uint64_t failures = 0;

	if (!collect_sorted_paths(root, &paths))
		return 1;

	for (i = 0; i < paths.len; i++) {
		const char *path = paths.items[i];
		struct stat sb;
		bool want = false;
		struct statx stx_basic;
		struct statx stx_btime;

		if (lstat(path, &sb) != 0) {
			failures++;
			printf("MASK-FAIL op=lstat path=%s errno=%d\n", path, errno);
			continue;
		}
		if (S_ISDIR(sb.st_mode) && !saw_dir) {
			saw_dir = true;
			want = true;
		} else if (S_ISREG(sb.st_mode) && !saw_reg) {
			saw_reg = true;
			want = true;
		} else if (S_ISLNK(sb.st_mode) && !saw_sym) {
			saw_sym = true;
			want = true;
		} else if ((S_ISCHR(sb.st_mode) || S_ISBLK(sb.st_mode) ||
			    S_ISFIFO(sb.st_mode) || S_ISSOCK(sb.st_mode)) &&
			   !saw_special) {
			saw_special = true;
			want = true;
		}
		if (!want)
			continue;

		checked++;
		memset(&stx_basic, 0, sizeof(stx_basic));
		if (statx(AT_FDCWD, path, AT_SYMLINK_NOFOLLOW,
			  STATX_BASIC_STATS, &stx_basic) != 0) {
			failures++;
			printf("MASK-FAIL op=statx(basic) path=%s errno=%d\n", path, errno);
			continue;
		}
		if ((stx_basic.stx_mask & STATX_BTIME) != 0 ||
		    stx_basic.stx_btime.tv_sec != 0 ||
		    stx_basic.stx_btime.tv_nsec != 0) {
			failures++;
			printf("MASK-FAIL unexpected-btime path=%s mask=0x%" PRIx32
			       " btime=%" PRId64 ".%" PRIu32 "\n",
			       path, (uint32_t)stx_basic.stx_mask,
			       (int64_t)stx_basic.stx_btime.tv_sec,
			       (uint32_t)stx_basic.stx_btime.tv_nsec);
		}
		if (((uint64_t)stx_basic.stx_attributes_mask & STATX_ATTR_COMPRESSED) == 0) {
			failures++;
			printf("MASK-FAIL missing-comp-mask(basic) path=%s\n", path);
		}

		memset(&stx_btime, 0, sizeof(stx_btime));
		if (statx(AT_FDCWD, path, AT_SYMLINK_NOFOLLOW,
			  STATX_BASIC_STATS | STATX_BTIME, &stx_btime) != 0) {
			failures++;
			printf("MASK-FAIL op=statx(btime) path=%s errno=%d\n", path, errno);
			continue;
		}
		if ((stx_btime.stx_mask & STATX_BTIME) == 0) {
			failures++;
			printf("MASK-FAIL missing-btime path=%s mask=0x%" PRIx32 "\n",
			       path, (uint32_t)stx_btime.stx_mask);
		}
		if (((uint64_t)stx_btime.stx_attributes_mask & STATX_ATTR_COMPRESSED) == 0) {
			failures++;
			printf("MASK-FAIL missing-comp-mask(btime) path=%s\n", path);
		}
	}

	str_vec_free(&paths, true);
	if (!saw_dir || !saw_reg) {
		failures++;
		printf("MASK-FAIL missing base inode types dir=%d reg=%d\n",
		       saw_dir ? 1 : 0, saw_reg ? 1 : 0);
	}
	printf("STATX-MASK-SUMMARY checked=%" PRIu64 " dir=%d reg=%d sym=%d special=%d failures=%" PRIu64 "\n",
	       checked, saw_dir ? 1 : 0, saw_reg ? 1 : 0, saw_sym ? 1 : 0,
	       saw_special ? 1 : 0, failures);
	fflush(stdout);
	return failures == 0 ? 0 : 2;
}

struct acl_target {
	char *rel_path;
	char kind[16];
};

struct acl_target_vec {
	struct acl_target *items;
	size_t len;
	size_t cap;
};

static void target_vec_free(struct acl_target_vec *v)
{
	size_t i;

	for (i = 0; i < v->len; i++)
		free(v->items[i].rel_path);
	free(v->items);
	v->items = NULL;
	v->len = 0;
	v->cap = 0;
}

static bool load_targets(const char *tsv_path, struct acl_target_vec *out)
{
	FILE *fp = fopen(tsv_path, "r");
	char line[1024];

	memset(out, 0, sizeof(*out));
	if (!fp) {
		fprintf(stderr, "ACL-ERR open targets %s: %s\n", tsv_path, strerror(errno));
		return false;
	}
	while (fgets(line, sizeof(line), fp)) {
		char *nl = strchr(line, '\n');
		char *tab;
		struct acl_target *t;

		if (nl)
			*nl = '\0';
		if (line[0] == '\0' || line[0] == '#')
			continue;
		tab = strchr(line, '\t');
		if (!tab) {
			fprintf(stderr, "ACL-ERR malformed target line: %s\n", line);
			fclose(fp);
			target_vec_free(out);
			return false;
		}
		*tab = '\0';
		if (out->len == out->cap) {
			size_t ncap = out->cap ? out->cap * 2 : 32;
			struct acl_target *nitems = realloc(out->items, ncap * sizeof(*nitems));

			if (!nitems) {
				fclose(fp);
				target_vec_free(out);
				return false;
			}
			out->items = nitems;
			out->cap = ncap;
		}
		t = &out->items[out->len++];
		t->rel_path = strdup(line);
		if (!t->rel_path) {
			fclose(fp);
			target_vec_free(out);
			return false;
		}
		if (snprintf(t->kind, sizeof(t->kind), "%s", tab + 1) >= (int)sizeof(t->kind)) {
			fprintf(stderr, "ACL-ERR target kind too long: %s\n", tab + 1);
			fclose(fp);
			target_vec_free(out);
			return false;
		}
	}
	fclose(fp);
	return true;
}

static void format_verdict(char *buf, size_t sz, bool ok, int err)
{
	if (ok)
		snprintf(buf, sz, "ALLOW");
	else if (err == EACCES)
		snprintf(buf, sz, "DENY");
	else
		snprintf(buf, sz, "ERR(%d:%s)", err, errno_name(err));
}

static void check_open_ro(const char *path, char *verdict, size_t sz)
{
	int fd;
	char ch;
	ssize_t n;

	errno = 0;
	fd = open(path, O_RDONLY);
	if (fd < 0) {
		format_verdict(verdict, sz, false, errno);
		return;
	}
	errno = 0;
	n = read(fd, &ch, 1);
	if (n < 0) {
		int e = errno;

		close(fd);
		snprintf(verdict, sz, "ERR(read:%d:%s)", e, errno_name(e));
		return;
	}
	close(fd);
	snprintf(verdict, sz, "ALLOW");
}

static void check_opendir(const char *path, char *verdict, size_t sz)
{
	DIR *d;

	errno = 0;
	d = opendir(path);
	if (!d) {
		format_verdict(verdict, sz, false, errno);
		return;
	}
	for (;;) {
		struct dirent *de;

		errno = 0;
		de = readdir(d);
		if (!de) {
			if (errno != 0) {
				int e = errno;

				closedir(d);
				snprintf(verdict, sz, "ERR(readdir:%d:%s)", e, errno_name(e));
				return;
			}
			break;
		}
	}
	closedir(d);
	snprintf(verdict, sz, "ALLOW");
}

static void check_search(const char *dir_path, char *verdict, size_t sz)
{
	char probe[PATH_MAX];
	struct stat st;
	int n = snprintf(probe, sizeof(probe), "%s/probe", dir_path);

	if (n < 0 || (size_t)n >= sizeof(probe)) {
		snprintf(verdict, sz, "ERR(ENAMETOOLONG)");
		return;
	}
	errno = 0;
	if (lstat(probe, &st) == 0)
		snprintf(verdict, sz, "ALLOW");
	else
		format_verdict(verdict, sz, false, errno);
}

static void check_access_op(const char *path, int mode, char *verdict, size_t sz)
{
	errno = 0;
	if (access(path, mode) == 0)
		snprintf(verdict, sz, "ALLOW");
	else
		format_verdict(verdict, sz, false, errno);
}

static void check_exec_op(const char *path, char *verdict, size_t sz)
{
	int pfd[2];
	pid_t pid;
	int child_err = 0;
	ssize_t rn;
	int status = 0;

	if (pipe2(pfd, O_CLOEXEC) != 0) {
		snprintf(verdict, sz, "ERR(pipe:%d)", errno);
		return;
	}
	fflush(stdout);
	fflush(stderr);
	pid = fork();
	if (pid < 0) {
		int e = errno;

		close(pfd[0]);
		close(pfd[1]);
		snprintf(verdict, sz, "ERR(fork:%d)", e);
		return;
	}
	if (pid == 0) {
		static char env_path[] = "PATH=/bin:/usr/bin";
		char *argv[2];
		char *envp[2];
		int err;
		ssize_t wn;

		close(pfd[0]);
		argv[0] = (char *)path;
		argv[1] = NULL;
		envp[0] = env_path;
		envp[1] = NULL;
		execve(path, argv, envp);
		err = errno;
		wn = write(pfd[1], &err, sizeof(err));
		if (wn != (ssize_t)sizeof(err))
			_exit(126);
		_exit(127);
	}
	close(pfd[1]);
	rn = read(pfd[0], &child_err, sizeof(child_err));
	close(pfd[0]);
	while (waitpid(pid, &status, 0) < 0 && errno == EINTR)
		;
	if (rn == (ssize_t)sizeof(child_err)) {
		format_verdict(verdict, sz, false, child_err);
	} else if (WIFEXITED(status) && WEXITSTATUS(status) == 0) {
		snprintf(verdict, sz, "ALLOW");
	} else {
		snprintf(verdict, sz, "ERR(exit:%d)",
			 WIFEXITED(status) ? WEXITSTATUS(status) : -1);
	}
}

static int run_persona_checks(const char *root,
			      const struct acl_target_vec *targets,
			      const char *persona_name)
{
	size_t i;

	for (i = 0; i < targets->len; i++) {
		const struct acl_target *t = &targets->items[i];
		char full[PATH_MAX];
		char v[64];
		int n = snprintf(full, sizeof(full), "%s%s", root, t->rel_path);

		if (n < 0 || (size_t)n >= sizeof(full)) {
			fprintf(stderr, "ACL-ERR path too long: %s%s\n", root, t->rel_path);
			return 1;
		}
		if (strcmp(t->kind, "file") == 0) {
			check_open_ro(full, v, sizeof(v));
			printf("%s\t%s\topen_ro\t%s\n", t->rel_path, persona_name, v);
			check_access_op(full, R_OK, v, sizeof(v));
			printf("%s\t%s\taccess_r\t%s\n", t->rel_path, persona_name, v);
			check_access_op(full, X_OK, v, sizeof(v));
			printf("%s\t%s\taccess_x\t%s\n", t->rel_path, persona_name, v);
		} else if (strcmp(t->kind, "script") == 0) {
			check_open_ro(full, v, sizeof(v));
			printf("%s\t%s\topen_ro\t%s\n", t->rel_path, persona_name, v);
			check_access_op(full, R_OK, v, sizeof(v));
			printf("%s\t%s\taccess_r\t%s\n", t->rel_path, persona_name, v);
			check_access_op(full, X_OK, v, sizeof(v));
			printf("%s\t%s\taccess_x\t%s\n", t->rel_path, persona_name, v);
			check_exec_op(full, v, sizeof(v));
			printf("%s\t%s\texec\t%s\n", t->rel_path, persona_name, v);
		} else if (strcmp(t->kind, "dir") == 0) {
			check_opendir(full, v, sizeof(v));
			printf("%s\t%s\topendir\t%s\n", t->rel_path, persona_name, v);
			check_search(full, v, sizeof(v));
			printf("%s\t%s\tsearch\t%s\n", t->rel_path, persona_name, v);
			check_access_op(full, R_OK, v, sizeof(v));
			printf("%s\t%s\taccess_r\t%s\n", t->rel_path, persona_name, v);
			check_access_op(full, X_OK, v, sizeof(v));
			printf("%s\t%s\taccess_x\t%s\n", t->rel_path, persona_name, v);
		} else {
			fprintf(stderr, "ACL-ERR unknown target kind: %s\n", t->kind);
			return 1;
		}
	}
	fflush(stdout);
	return 0;
}

static bool parse_supp_groups(const char *csv, gid_t *out, size_t max_n, size_t *count_out)
{
	char *copy;
	char *p;
	size_t n = 0;

	*count_out = 0;
	if (strcmp(csv, "-") == 0 || csv[0] == '\0')
		return true;
	copy = strdup(csv);
	if (!copy)
		return false;
	p = copy;
	while (p && *p != '\0') {
		char *comma = strchr(p, ',');
		char *end = NULL;
		unsigned long val;

		if (comma)
			*comma = '\0';
		if (n >= max_n) {
			free(copy);
			return false;
		}
		errno = 0;
		val = strtoul(p, &end, 10);
		if (errno != 0 || !end || *end != '\0') {
			free(copy);
			return false;
		}
		out[n++] = (gid_t)val;
		p = comma ? comma + 1 : NULL;
	}
	free(copy);
	*count_out = n;
	return true;
}

static int do_acl_matrix(const char *root, const char *targets_tsv,
			 const char *personas_tsv)
{
	struct acl_target_vec targets;
	FILE *fp;
	char line[1024];
	int rc = 0;
	uint64_t ro_ok = 0;
	uint64_t ro_fail = 0;

	if (!load_targets(targets_tsv, &targets))
		return 1;

	fp = fopen(personas_tsv, "r");
	if (!fp) {
		fprintf(stderr, "ACL-ERR open personas %s: %s\n", personas_tsv, strerror(errno));
		target_vec_free(&targets);
		return 1;
	}

	while (fgets(line, sizeof(line), fp)) {
		char *nl = strchr(line, '\n');
		char *t1, *t2, *t3;
		unsigned long uid_v, gid_v;
		gid_t supp[64];
		size_t nsupp = 0;
		pid_t pid;
		int status = 0;

		if (nl)
			*nl = '\0';
		if (line[0] == '\0' || line[0] == '#')
			continue;
		t1 = strchr(line, '\t');
		t2 = t1 ? strchr(t1 + 1, '\t') : NULL;
		t3 = t2 ? strchr(t2 + 1, '\t') : NULL;
		if (!t1 || !t2 || !t3) {
			fprintf(stderr, "ACL-ERR malformed persona line: %s\n", line);
			rc = 1;
			break;
		}
		*t1 = '\0';
		*t2 = '\0';
		*t3 = '\0';
		uid_v = strtoul(t1 + 1, NULL, 10);
		gid_v = strtoul(t2 + 1, NULL, 10);
		if (!parse_supp_groups(t3 + 1, supp, 64, &nsupp)) {
			fprintf(stderr, "ACL-ERR bad supplementary groups for %s: %s\n",
				line, t3 + 1);
			rc = 1;
			break;
		}

		fflush(stdout);
		fflush(stderr);
		pid = fork();
		if (pid < 0) {
			fprintf(stderr, "ACL-ERR fork failed: %s\n", strerror(errno));
			rc = 1;
			break;
		}
		if (pid == 0) {
			int child_rc;

			if (setgroups(nsupp, supp) != 0) {
				fprintf(stderr, "ACL-ERR setgroups(%s) failed: %s\n",
					line, strerror(errno));
				_exit(10);
			}
			if (setresgid((gid_t)gid_v, (gid_t)gid_v, (gid_t)gid_v) != 0) {
				fprintf(stderr, "ACL-ERR setresgid(%s) failed: %s\n",
					line, strerror(errno));
				_exit(11);
			}
			if (setresuid((uid_t)uid_v, (uid_t)uid_v, (uid_t)uid_v) != 0) {
				fprintf(stderr, "ACL-ERR setresuid(%s) failed: %s\n",
					line, strerror(errno));
				_exit(12);
			}
			if (getuid() != (uid_t)uid_v || geteuid() != (uid_t)uid_v ||
			    getgid() != (gid_t)gid_v || getegid() != (gid_t)gid_v) {
				fprintf(stderr, "ACL-ERR credential switch mismatch for %s\n", line);
				_exit(13);
			}
			child_rc = run_persona_checks(root, &targets, line);
			_exit(child_rc);
		}
		while (waitpid(pid, &status, 0) < 0 && errno == EINTR)
			;
		if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
			fprintf(stderr, "ACL-ERR persona %s exited abnormally (status=%d)\n",
				line, status);
			rc = 1;
			break;
		}
	}
	fclose(fp);

	/* Also confirm access(W_OK) returns EROFS on the read-only mount. */
	if (rc == 0 && targets.len > 0) {
		size_t i;
		bool did_file = false;
		bool did_dir = false;

		for (i = 0; i < targets.len && (!did_file || !did_dir); i++) {
			char full[PATH_MAX];
			const struct acl_target *t = &targets.items[i];

			if (strcmp(t->kind, "dir") == 0) {
				if (did_dir)
					continue;
				did_dir = true;
			} else {
				if (did_file)
					continue;
				did_file = true;
			}
			if (snprintf(full, sizeof(full), "%s%s", root, t->rel_path) >=
			    (int)sizeof(full)) {
				ro_fail++;
				continue;
			}
			errno = 0;
			if (access(full, W_OK) == -1 && errno == EROFS)
				ro_ok++;
			else
				ro_fail++;
		}
		fprintf(stderr, "RO-WRITE-CHECK ok=%" PRIu64 " fail=%" PRIu64 "\n",
			ro_ok, ro_fail);
		if (ro_fail != 0)
			rc = 2;
	}

	target_vec_free(&targets);
	fflush(stdout);
	return rc;
}

static int do_acl_matrix_current(const char *root, const char *targets_tsv,
				 const char *persona_name)
{
	struct acl_target_vec targets;
	int rc;

	if (!load_targets(targets_tsv, &targets))
		return 1;
	rc = run_persona_checks(root, &targets, persona_name);
	target_vec_free(&targets);
	return rc;
}

static int do_default_acl_check(const char *root, const char *expected_tsv)
{
	FILE *fp = fopen(expected_tsv, "r");
	char line[2048];
	uint64_t checked = 0;
	uint64_t failures = 0;

	if (!fp) {
		fprintf(stderr, "DEFACL-ERR open %s: %s\n", expected_tsv, strerror(errno));
		return 1;
	}
	while (fgets(line, sizeof(line), fp)) {
		char *nl = strchr(line, '\n');
		char *tab;
		char full[PATH_MAX];
		ssize_t len;
		unsigned char *buf = NULL;
		char *hex = NULL;
		ssize_t k;

		if (nl)
			*nl = '\0';
		if (line[0] == '\0' || line[0] == '#')
			continue;
		tab = strchr(line, '\t');
		if (!tab) {
			failures++;
			printf("DEFACL-FAIL malformed line\n");
			continue;
		}
		*tab = '\0';
		if (snprintf(full, sizeof(full), "%s%s", root, line) >= (int)sizeof(full)) {
			failures++;
			printf("DEFACL-FAIL path=%s path-too-long\n", line);
			continue;
		}
		checked++;

		len = lgetxattr(full, "system.posix_acl_default", NULL, 0);
		if (len <= 0) {
			failures++;
			printf("DEFACL-FAIL path=%s op=lgetxattr(0) rc=%zd errno=%d(%s)\n",
			       line, len, errno, errno_name(errno));
			continue;
		}
		buf = malloc((size_t)len);
		hex = malloc((size_t)len * 2 + 1);
		if (!buf || !hex) {
			free(buf);
			free(hex);
			fclose(fp);
			return 1;
		}
		if (lgetxattr(full, "system.posix_acl_default", buf, (size_t)len) != len) {
			failures++;
			printf("DEFACL-FAIL path=%s op=lgetxattr errno=%d(%s)\n",
			       line, errno, errno_name(errno));
			free(buf);
			free(hex);
			continue;
		}
		for (k = 0; k < len; k++)
			sprintf(hex + k * 2, "%02x", (unsigned int)buf[k]);
		hex[len * 2] = '\0';
		if (strcmp(hex, tab + 1) != 0) {
			failures++;
			printf("DEFACL-FAIL path=%s got=%s want=%s\n", line, hex, tab + 1);
		}
		free(buf);
		free(hex);
	}
	fclose(fp);

	if (checked == 0) {
		failures++;
		printf("DEFACL-FAIL checked=0\n");
	}
	printf("DEFAULT-ACL-SUMMARY checked=%" PRIu64 " failures=%" PRIu64 "\n",
	       checked, failures);
	fflush(stdout);
	return failures == 0 ? 0 : 2;
}

int main(int argc, char **argv)
{
	if (argc == 4 && strcmp(argv[1], "mount") == 0)
		return do_mount(argv[2], argv[3]);
	if (argc == 3 && strcmp(argv[1], "umount") == 0)
		return do_umount(argv[2]);
	if ((argc == 3 || argc == 4) && strcmp(argv[1], "statx") == 0)
		return do_statx(argv[2], argc == 4 ? argv[3] : NULL);
	if (argc == 3 && strcmp(argv[1], "statx-mask-check") == 0)
		return do_statx_mask_check(argv[2]);
	if (argc == 5 && strcmp(argv[1], "acl-matrix") == 0)
		return do_acl_matrix(argv[2], argv[3], argv[4]);
	if (argc == 5 && strcmp(argv[1], "acl-matrix-current") == 0)
		return do_acl_matrix_current(argv[2], argv[3], argv[4]);
	if (argc == 4 && strcmp(argv[1], "default-acl-check") == 0)
		return do_default_acl_check(argv[2], argv[3]);

	fprintf(stderr,
		"usage: %s mount <dev> <mnt> | umount <mnt> | statx <root> [prefix] | "
		"statx-mask-check <root> | acl-matrix <root> <targets> <personas> | "
		"acl-matrix-current <root> <targets> <persona> | default-acl-check <root> <expected>\n",
		argv[0]);
	return 1;
}
