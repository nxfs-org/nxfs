/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static VM helper for NXFS read-only xattr parity and error-semantics tests.
 *
 * Usage:
 *   vm-xattr-check mount <dev> <mnt>
 *   vm-xattr-check umount <mnt>
 *   vm-xattr-check dump <root> [display-prefix]
 *   vm-xattr-check list <root> [display-prefix]
 *   vm-xattr-check list-user <root>	(the same as an ordinary user)
 *   vm-xattr-check verify <root>
 */
#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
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
#include <sys/xattr.h>
#include <unistd.h>

#ifndef EUCLEAN
#define EUCLEAN 117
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
	case E2BIG:
		return "E2BIG";
	case ENAMETOOLONG:
		return "ENAMETOOLONG";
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

/* Matches GNU attr libmisc/quote.c escaping for getfattr output. */
static void print_quoted(const char *s, const char *extra)
{
	const unsigned char *p = (const unsigned char *)s;

	for (; *p != '\0'; p++) {
		if (*p == '\\') {
			fputs("\\\\", stdout);
		} else if (*p < 0x20 || *p >= 0x7f) {
			printf("\\%03o", (unsigned int)*p);
		} else if (extra && strchr(extra, (int)*p)) {
			putchar('\\');
			putchar((int)*p);
		} else {
			putchar((int)*p);
		}
	}
}

static void print_display_path(const char *path, const char *root,
			       const char *display_prefix)
{
	if (display_prefix) {
		size_t rlen = strlen(root);

		if (strncmp(path, root, rlen) == 0 &&
		    (path[rlen] == '\0' || path[rlen] == '/')) {
			print_quoted(display_prefix, "\n\r");
			print_quoted(path + rlen, "\n\r");
			return;
		}
	}
	print_quoted(path, "\n\r");
}

static bool read_sorted_xattr_names(const char *path, char **raw_out,
				    size_t *raw_len_out, struct str_vec *names)
{
	ssize_t len;
	char *buf;
	char *p;
	char *end;

	*raw_out = NULL;
	*raw_len_out = 0;
	memset(names, 0, sizeof(*names));

	len = llistxattr(path, NULL, 0);
	if (len < 0) {
		fprintf(stderr, "XATTR-ERR op=llistxattr(0) path=%s errno=%d name=%s\n",
			path, errno, errno_name(errno));
		return false;
	}
	if (len == 0)
		return true;

	buf = malloc((size_t)len);
	if (!buf) {
		fprintf(stderr, "XATTR-ERR out of memory\n");
		return false;
	}
	if (llistxattr(path, buf, (size_t)len) != len) {
		fprintf(stderr, "XATTR-ERR op=llistxattr path=%s errno=%d name=%s\n",
			path, errno, errno_name(errno));
		free(buf);
		return false;
	}
	if (buf[len - 1] != '\0') {
		fprintf(stderr, "XATTR-ERR unterminated listxattr buffer for %s\n", path);
		free(buf);
		return false;
	}

	p = buf;
	end = buf + len;
	while (p < end) {
		if (!str_vec_push(names, p)) {
			free(buf);
			str_vec_free(names, false);
			fprintf(stderr, "XATTR-ERR out of memory\n");
			return false;
		}
		p += strlen(p) + 1;
	}
	if (names->len > 1)
		qsort(names->items, names->len, sizeof(*names->items), cmp_strptr);

	*raw_out = buf;
	*raw_len_out = (size_t)len;
	return true;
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

static int do_dump(const char *root, const char *display_prefix)
{
	struct str_vec paths;
	size_t i;

	if (!collect_sorted_paths(root, &paths))
		return 1;

	for (i = 0; i < paths.len; i++) {
		const char *path = paths.items[i];
		char *raw = NULL;
		size_t raw_len = 0;
		struct str_vec names;
		size_t j;

		if (!read_sorted_xattr_names(path, &raw, &raw_len, &names)) {
			str_vec_free(&paths, true);
			return 1;
		}
		if (names.len == 0) {
			free(raw);
			str_vec_free(&names, false);
			continue;
		}

		fputs("# file: ", stdout);
		print_display_path(path, root, display_prefix);
		putchar('\n');

		for (j = 0; j < names.len; j++) {
			const char *name = names.items[j];
			ssize_t vlen = lgetxattr(path, name, NULL, 0);
			unsigned char *vbuf = NULL;
			ssize_t k;

			if (vlen < 0) {
				fprintf(stderr,
					"XATTR-ERR op=lgetxattr(0) path=%s attr=%s errno=%d name=%s\n",
					path, name, errno, errno_name(errno));
				free(raw);
				str_vec_free(&names, false);
				str_vec_free(&paths, true);
				return 1;
			}
			if (vlen > 0) {
				vbuf = malloc((size_t)vlen);
				if (!vbuf) {
					fprintf(stderr, "XATTR-ERR out of memory\n");
					free(raw);
					str_vec_free(&names, false);
					str_vec_free(&paths, true);
					return 1;
				}
				if (lgetxattr(path, name, vbuf, (size_t)vlen) != vlen) {
					fprintf(stderr,
						"XATTR-ERR op=lgetxattr path=%s attr=%s errno=%d name=%s\n",
						path, name, errno, errno_name(errno));
					free(vbuf);
					free(raw);
					str_vec_free(&names, false);
					str_vec_free(&paths, true);
					return 1;
				}
			}

			print_quoted(name, "=\n\r");
			fputs("=0x", stdout);
			for (k = 0; k < vlen; k++)
				printf("%02x", (unsigned int)vbuf[k]);
			putchar('\n');
			free(vbuf);
		}
		putchar('\n');

		free(raw);
		str_vec_free(&names, false);
	}

	fflush(stdout);
	str_vec_free(&paths, true);
	return 0;
}

static int do_list(const char *root, const char *display_prefix)
{
	struct str_vec paths;
	size_t i;

	if (!collect_sorted_paths(root, &paths))
		return 1;

	for (i = 0; i < paths.len; i++) {
		const char *path = paths.items[i];
		char *raw = NULL;
		size_t raw_len = 0;
		struct str_vec names;
		size_t j;

		if (!read_sorted_xattr_names(path, &raw, &raw_len, &names)) {
			str_vec_free(&paths, true);
			return 1;
		}
		if (names.len > 0) {
			print_display_path(path, root, display_prefix);
			putchar('|');
			for (j = 0; j < names.len; j++) {
				if (j > 0)
					putchar(',');
				print_quoted(names.items[j], ",\n\r");
			}
			putchar('\n');
		}
		free(raw);
		str_vec_free(&names, false);
	}

	fflush(stdout);
	str_vec_free(&paths, true);
	return 0;
}

struct verify_stats {
	uint64_t erange;
	uint64_t enodata;
	uint64_t erofs;
	uint64_t size0;
	uint64_t failures;
};

static void check_errno(struct verify_stats *st, const char *op,
			const char *path, const char *attr,
			ssize_t rc, int got_errno, int want_errno,
			uint64_t *counter)
{
	if (rc == -1 && got_errno == want_errno) {
		(*counter)++;
		return;
	}
	st->failures++;
	printf("CHECK-FAIL op=%s path=%s attr=%s rc=%zd got=%d(%s) want=%d(%s)\n",
	       op, path, attr ? attr : "-", rc, got_errno, errno_name(got_errno),
	       want_errno, errno_name(want_errno));
}

static void check_ro_writes(struct verify_stats *st, const char *path,
			    const char *existing_attr, bool is_symlink)
{
	static const char *const probe_names[] = {
		"user.nxfs_ro_test",
		"trusted.nxfs_ro_test",
		"security.nxfs_ro_test",
		"system.nxfs_ro_test",
		"nex.sys.nxfs_ro_test",
	};
	size_t i;

	for (i = 0; i < sizeof(probe_names) / sizeof(probe_names[0]); i++) {
		const char *n = probe_names[i];
		int rc;

		errno = 0;
		rc = lsetxattr(path, n, "v", 1, 0);
		check_errno(st, "lsetxattr", path, n, rc, errno, EROFS, &st->erofs);

		errno = 0;
		rc = lsetxattr(path, n, "v", 1, XATTR_CREATE);
		check_errno(st, "lsetxattr(CREATE)", path, n, rc, errno, EROFS, &st->erofs);

		errno = 0;
		rc = lsetxattr(path, n, "v", 1, XATTR_REPLACE);
		check_errno(st, "lsetxattr(REPLACE)", path, n, rc, errno, EROFS, &st->erofs);

		errno = 0;
		rc = lremovexattr(path, n);
		check_errno(st, "lremovexattr", path, n, rc, errno, EROFS, &st->erofs);
	}

	if (existing_attr) {
		int rc;

		errno = 0;
		rc = lsetxattr(path, existing_attr, "x", 1, 0);
		check_errno(st, "lsetxattr(existing)", path, existing_attr,
			    rc, errno, EROFS, &st->erofs);

		errno = 0;
		rc = lsetxattr(path, existing_attr, "x", 1, XATTR_REPLACE);
		check_errno(st, "lsetxattr(existing-REPLACE)", path, existing_attr,
			    rc, errno, EROFS, &st->erofs);

		errno = 0;
		rc = lremovexattr(path, existing_attr);
		check_errno(st, "lremovexattr(existing)", path, existing_attr,
			    rc, errno, EROFS, &st->erofs);
	}

	if (!is_symlink) {
		int rc;

		errno = 0;
		rc = setxattr(path, "user.nxfs_ro_nonl", "v", 1, 0);
		check_errno(st, "setxattr", path, "user.nxfs_ro_nonl",
			    rc, errno, EROFS, &st->erofs);

		errno = 0;
		rc = removexattr(path, "user.nxfs_ro_nonl");
		check_errno(st, "removexattr", path, "user.nxfs_ro_nonl",
			    rc, errno, EROFS, &st->erofs);
	}
}

static void check_missing_attrs(struct verify_stats *st, const char *path)
{
	static const char *const missing[] = {
		"user.nxfs_missing_attr",
		"trusted.nxfs_missing_attr",
		"security.nxfs_missing_attr",
		"system.nxfs_missing_attr",
		"nex.sys.nxfs_missing_attr",
	};
	unsigned char buf[64];
	size_t i;

	for (i = 0; i < sizeof(missing) / sizeof(missing[0]); i++) {
		const char *n = missing[i];
		/* Of system.* only the ACLs are known. */
		int want = strncmp(n, "system.", 7) ? ENODATA : EOPNOTSUPP;
		ssize_t rc;

		errno = 0;
		rc = lgetxattr(path, n, NULL, 0);
		check_errno(st, "lgetxattr(0,missing)", path, n,
			    rc, errno, want, &st->enodata);

		errno = 0;
		rc = lgetxattr(path, n, buf, sizeof(buf));
		check_errno(st, "lgetxattr(missing)", path, n,
			    rc, errno, want, &st->enodata);
	}
}

static int do_verify(const char *root)
{
	struct str_vec paths;
	struct verify_stats st;
	bool checked_reg = false;
	bool checked_dir = false;
	bool checked_sym = false;
	bool checked_empty_xattr = false;
	size_t i;

	memset(&st, 0, sizeof(st));
	if (!collect_sorted_paths(root, &paths))
		return 1;

	for (i = 0; i < paths.len; i++) {
		const char *path = paths.items[i];
		struct stat sb;
		char *raw = NULL;
		size_t raw_len = 0;
		struct str_vec names;
		size_t j;
		const char *first_attr = NULL;

		if (lstat(path, &sb) != 0) {
			st.failures++;
			printf("CHECK-FAIL op=lstat path=%s errno=%d\n", path, errno);
			continue;
		}
		if (!read_sorted_xattr_names(path, &raw, &raw_len, &names)) {
			st.failures++;
			continue;
		}

		if (raw_len == 0) {
			char small[32];
			ssize_t rc = llistxattr(path, small, sizeof(small));

			if (rc == 0) {
				st.size0++;
				checked_empty_xattr = true;
			} else {
				st.failures++;
				printf("CHECK-FAIL op=llistxattr(empty) path=%s rc=%zd errno=%d\n",
				       path, rc, errno);
			}
			if (!checked_empty_xattr || S_ISREG(sb.st_mode))
				check_missing_attrs(&st, path);
		} else {
			char *short_buf = malloc(raw_len);

			st.size0++;
			first_attr = names.items[0];
			if (!short_buf) {
				st.failures++;
			} else {
				ssize_t rc;

				errno = 0;
				rc = llistxattr(path, short_buf, 1);
				check_errno(&st, "llistxattr(1)", path, NULL,
					    rc, errno, ERANGE, &st.erange);

				if (raw_len > 1) {
					errno = 0;
					rc = llistxattr(path, short_buf, raw_len - 1);
					check_errno(&st, "llistxattr(len-1)", path, NULL,
						    rc, errno, ERANGE, &st.erange);
				}
				free(short_buf);
			}

			for (j = 0; j < names.len; j++) {
				const char *name = names.items[j];
				ssize_t vlen = lgetxattr(path, name, NULL, 0);

				if (vlen < 0) {
					st.failures++;
					printf("CHECK-FAIL op=lgetxattr(0) path=%s attr=%s errno=%d(%s)\n",
					       path, name, errno, errno_name(errno));
					continue;
				}
				st.size0++;
				if (vlen == 0) {
					unsigned char tmp[16];
					ssize_t rc = lgetxattr(path, name, tmp, sizeof(tmp));

					if (rc != 0) {
						st.failures++;
						printf("CHECK-FAIL op=lgetxattr(0val) path=%s attr=%s rc=%zd errno=%d\n",
						       path, name, rc, errno);
					}
				} else if (vlen > 1) {
					unsigned char *sbuf = malloc((size_t)vlen);

					if (!sbuf) {
						st.failures++;
					} else {
						ssize_t rc;

						errno = 0;
						rc = lgetxattr(path, name, sbuf, 1);
						check_errno(&st, "lgetxattr(1)", path, name,
							    rc, errno, ERANGE, &st.erange);

						errno = 0;
						rc = lgetxattr(path, name, sbuf, (size_t)vlen - 1);
						check_errno(&st, "lgetxattr(len-1)", path, name,
							    rc, errno, ERANGE, &st.erange);

						rc = lgetxattr(path, name, sbuf, (size_t)vlen);
						if (rc != vlen) {
							st.failures++;
							printf("CHECK-FAIL op=lgetxattr(exact) path=%s attr=%s rc=%zd want=%zd errno=%d\n",
							       path, name, rc, vlen, errno);
						}
						free(sbuf);
					}
				}
			}
		}

		if (S_ISDIR(sb.st_mode) && !checked_dir) {
			checked_dir = true;
			check_missing_attrs(&st, path);
			check_ro_writes(&st, path, first_attr, false);
		} else if (S_ISREG(sb.st_mode) && !checked_reg && first_attr) {
			checked_reg = true;
			check_missing_attrs(&st, path);
			check_ro_writes(&st, path, first_attr, false);
		} else if (S_ISLNK(sb.st_mode) && !checked_sym) {
			checked_sym = true;
			check_missing_attrs(&st, path);
			check_ro_writes(&st, path, first_attr, true);
		}

		free(raw);
		str_vec_free(&names, false);
	}

	str_vec_free(&paths, true);

	if (!checked_dir || !checked_reg || !checked_sym) {
		st.failures++;
		printf("CHECK-FAIL missing inode types checked_dir=%d checked_reg=%d checked_sym=%d\n",
		       checked_dir ? 1 : 0, checked_reg ? 1 : 0, checked_sym ? 1 : 0);
	}
	if (st.erange == 0 || st.enodata == 0 || st.erofs == 0 || st.size0 == 0) {
		st.failures++;
		printf("CHECK-FAIL incomplete coverage erange=%" PRIu64 " enodata=%" PRIu64
		       " erofs=%" PRIu64 " size0=%" PRIu64 "\n",
		       st.erange, st.enodata, st.erofs, st.size0);
	}

	printf("VERIFY-SUMMARY erange=%" PRIu64 " enodata=%" PRIu64 " erofs=%" PRIu64
	       " size0=%" PRIu64 " failures=%" PRIu64 "\n",
	       st.erange, st.enodata, st.erofs, st.size0, st.failures);
	fflush(stdout);
	return st.failures == 0 ? 0 : 2;
}

int main(int argc, char **argv)
{
	if (argc == 4 && strcmp(argv[1], "mount") == 0)
		return do_mount(argv[2], argv[3]);
	if (argc == 3 && strcmp(argv[1], "umount") == 0)
		return do_umount(argv[2]);
	if ((argc == 3 || argc == 4) && strcmp(argv[1], "dump") == 0)
		return do_dump(argv[2], argc == 4 ? argv[3] : NULL);
	if ((argc == 3 || argc == 4) && strcmp(argv[1], "list") == 0)
		return do_list(argv[2], argc == 4 ? argv[3] : NULL);
	if (argc == 3 && strcmp(argv[1], "list-user") == 0) {
		if (setgroups(0, NULL) || setgid(65534) || setuid(65534)) {
			perror("list-user");
			return 1;
		}
		return do_list(argv[2], NULL);
	}
	if (argc == 3 && strcmp(argv[1], "verify") == 0)
		return do_verify(argv[2]);

	fprintf(stderr,
		"usage: %s mount <dev> <mnt> | umount <mnt> | dump <root> [prefix] | list <root> [prefix] | list-user <root> | verify <root>\n",
		argv[0]);
	return 1;
}
