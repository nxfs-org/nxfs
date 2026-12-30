/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Static VM and host helper for NXFS memory-pressure and allocation-context
 * testing (run-mem.sh).
 *
 * Modes:
 *   vm-mem-stress self-test
 *   vm-mem-stress mount <dev> <mnt>
 *   vm-mem-stress umount <mnt>
 *   vm-mem-stress ref <root>
 *   vm-mem-stress verify <mnt> <ref.tsv>
 *   vm-mem-stress stress <pop_mnt> <large_mnt> <pop_ref.tsv> <large_ref.tsv> <secs>
 *   vm-mem-stress failslab <pop_mnt> <large_mnt> <pop_ref.tsv> <large_ref.tsv>
 *   vm-mem-stress remount <dev_a> <dev_b> <mnt_a> <mnt_b> <pop_ref.tsv> <large_ref.tsv> <rounds>
 */
#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#ifndef STATX_BASIC_STATS
#define STATX_BASIC_STATS 0x000007ffU
#endif

#ifndef STATX_BTIME
#define STATX_BTIME 0x00000800U
#endif

/* ======================================================================
 * Self-contained SHA-256 (FIPS 180-4)
 * ====================================================================== */

struct sha256_ctx {
	uint32_t state[8];
	uint64_t bitlen;
	uint8_t buf[64];
	size_t buflen;
};

static const uint32_t SHA256_K[64] = {
	0x428a2f98U, 0x71374491U, 0xb5c0fbcfU, 0xe9b5dba5U,
	0x3956c25bU, 0x59f111f1U, 0x923f82a4U, 0xab1c5ed5U,
	0xd807aa98U, 0x12835b01U, 0x243185beU, 0x550c7dc3U,
	0x72be5d74U, 0x80deb1feU, 0x9bdc06a7U, 0xc19bf174U,
	0xe49b69c1U, 0xefbe4786U, 0x0fc19dc6U, 0x240ca1ccU,
	0x2de92c6fU, 0x4a7484aaU, 0x5cb0a9dcU, 0x76f988daU,
	0x983e5152U, 0xa831c66dU, 0xb00327c8U, 0xbf597fc7U,
	0xc6e00bf3U, 0xd5a79147U, 0x06ca6351U, 0x14292967U,
	0x27b70a85U, 0x2e1b2138U, 0x4d2c6dfcU, 0x53380d13U,
	0x650a7354U, 0x766a0abbU, 0x81c2c92eU, 0x92722c85U,
	0xa2bfe8a1U, 0xa81a664bU, 0xc24b8b70U, 0xc76c51a3U,
	0xd192e819U, 0xd6990624U, 0xf40e3585U, 0x106aa070U,
	0x19a4c116U, 0x1e376c08U, 0x2748774cU, 0x34b0bcb5U,
	0x391c0cb3U, 0x4ed8aa4aU, 0x5b9cca4fU, 0x682e6ff3U,
	0x748f82eeU, 0x78a5636fU, 0x84c87814U, 0x8cc70208U,
	0x90befffaU, 0xa4506cebU, 0xbef9a3f7U, 0xc67178f2U,
};

static inline uint32_t rotr32(uint32_t x, unsigned int n)
{
	return (x >> n) | (x << (32U - n));
}

static void sha256_transform(struct sha256_ctx *c, const uint8_t block[64])
{
	uint32_t w[64];
	uint32_t a, b, cc, d, e, f, g, h;
	int i;

	for (i = 0; i < 16; i++) {
		w[i] = ((uint32_t)block[i * 4] << 24) |
		       ((uint32_t)block[i * 4 + 1] << 16) |
		       ((uint32_t)block[i * 4 + 2] << 8) |
		       ((uint32_t)block[i * 4 + 3]);
	}
	for (i = 16; i < 64; i++) {
		uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^
			      (w[i - 15] >> 3);
		uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^
			      (w[i - 2] >> 10);
		w[i] = w[i - 16] + s0 + w[i - 7] + s1;
	}

	a = c->state[0];
	b = c->state[1];
	cc = c->state[2];
	d = c->state[3];
	e = c->state[4];
	f = c->state[5];
	g = c->state[6];
	h = c->state[7];

	for (i = 0; i < 64; i++) {
		uint32_t s1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
		uint32_t ch = (e & f) ^ ((~e) & g);
		uint32_t temp1 = h + s1 + ch + SHA256_K[i] + w[i];
		uint32_t s0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
		uint32_t maj = (a & b) ^ (a & cc) ^ (b & cc);
		uint32_t temp2 = s0 + maj;

		h = g;
		g = f;
		f = e;
		e = d + temp1;
		d = cc;
		cc = b;
		b = a;
		a = temp1 + temp2;
	}

	c->state[0] += a;
	c->state[1] += b;
	c->state[2] += cc;
	c->state[3] += d;
	c->state[4] += e;
	c->state[5] += f;
	c->state[6] += g;
	c->state[7] += h;
}

static void sha256_init(struct sha256_ctx *c)
{
	c->state[0] = 0x6a09e667U;
	c->state[1] = 0xbb67ae85U;
	c->state[2] = 0x3c6ef372U;
	c->state[3] = 0xa54ff53aU;
	c->state[4] = 0x510e527fU;
	c->state[5] = 0x9b05688cU;
	c->state[6] = 0x1f83d9abU;
	c->state[7] = 0x5be0cd19U;
	c->bitlen = 0;
	c->buflen = 0;
}

static void sha256_update(struct sha256_ctx *c, const void *data, size_t len)
{
	const uint8_t *p = data;

	while (len > 0) {
		size_t take = 64 - c->buflen;

		if (take > len)
			take = len;
		memcpy(c->buf + c->buflen, p, take);
		c->buflen += take;
		p += take;
		len -= take;
		if (c->buflen == 64) {
			sha256_transform(c, c->buf);
			c->bitlen += 512;
			c->buflen = 0;
		}
	}
}

static void sha256_final_hex(struct sha256_ctx *c, char out[65])
{
	static const char hex[] = "0123456789abcdef";
	uint64_t total_bits = c->bitlen + (uint64_t)c->buflen * 8U;
	uint8_t digest[32];
	size_t i;

	c->buf[c->buflen++] = 0x80U;
	if (c->buflen > 56) {
		memset(c->buf + c->buflen, 0, 64 - c->buflen);
		sha256_transform(c, c->buf);
		c->buflen = 0;
	}
	memset(c->buf + c->buflen, 0, 56 - c->buflen);
	for (i = 0; i < 8; i++)
		c->buf[56 + i] = (uint8_t)(total_bits >> (56U - i * 8U));
	sha256_transform(c, c->buf);

	for (i = 0; i < 8; i++) {
		digest[i * 4] = (uint8_t)(c->state[i] >> 24);
		digest[i * 4 + 1] = (uint8_t)(c->state[i] >> 16);
		digest[i * 4 + 2] = (uint8_t)(c->state[i] >> 8);
		digest[i * 4 + 3] = (uint8_t)(c->state[i]);
	}
	for (i = 0; i < 32; i++) {
		out[i * 2] = hex[digest[i] >> 4];
		out[i * 2 + 1] = hex[digest[i] & 0x0fU];
	}
	out[64] = '\0';
}

static int cmd_self_test(void)
{
	struct sha256_ctx ctx;
	char hex[65];

	sha256_init(&ctx);
	sha256_final_hex(&ctx, hex);
	if (strcmp(hex, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855") != 0) {
		fprintf(stderr, "SHA-256 empty vector mismatch: %s\n", hex);
		return 1;
	}
	sha256_init(&ctx);
	sha256_update(&ctx, "abc", 3);
	sha256_final_hex(&ctx, hex);
	if (strcmp(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad") != 0) {
		fprintf(stderr, "SHA-256 abc vector mismatch: %s\n", hex);
		return 1;
	}
	printf("SELF-TEST-OK\n");
	return 0;
}

/* ======================================================================
 * Path, time, and sysfs helpers
 * ====================================================================== */

static bool join_path(char *out, size_t cap, const char *a, const char *b)
{
	size_t la = strlen(a);
	size_t lb = strlen(b);
	bool need_slash = la > 0 && a[la - 1] != '/' && lb > 0 && b[0] != '/';
	size_t total = la + (need_slash ? 1 : 0) + lb;

	if (total + 1 > cap)
		return false;
	memcpy(out, a, la);
	if (need_slash) {
		out[la] = '/';
		memcpy(out + la + 1, b, lb);
	} else {
		memcpy(out + la, b, lb);
	}
	out[total] = '\0';
	return true;
}

static uint64_t mono_ms(void)
{
	struct timespec ts;

	if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
		return 0;
	return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)ts.tv_nsec / 1000000ULL;
}

static void sleep_ms(unsigned int ms)
{
	struct timespec ts;

	ts.tv_sec = ms / 1000U;
	ts.tv_nsec = (long)(ms % 1000U) * 1000000L;
	while (nanosleep(&ts, &ts) == -1 && errno == EINTR)
		;
}

static bool write_text_file(const char *path, const char *text)
{
	int fd = open(path, O_WRONLY);
	size_t len;
	ssize_t n;

	if (fd < 0)
		return false;
	len = strlen(text);
	n = write(fd, text, len);
	close(fd);
	return n == (ssize_t)len;
}

static void set_oom_score_adj(const char *val)
{
	(void)write_text_file("/proc/self/oom_score_adj", val);
}

static bool is_mem_err(int err)
{
	return err == ENOMEM || err == EIO;
}

static uint64_t read_mem_available_kb(void)
{
	FILE *fp = fopen("/proc/meminfo", "r");
	char line[256];
	uint64_t val = 0;

	if (!fp)
		return 0;
	while (fgets(line, sizeof(line), fp) != NULL) {
		if (strncmp(line, "MemAvailable:", 13) == 0) {
			unsigned long long kb = 0;
			if (sscanf(line + 13, "%llu", &kb) == 1)
				val = (uint64_t)kb;
			break;
		}
	}
	fclose(fp);
	return val;
}

/* ======================================================================
 * Reference entry representation and hashing
 * ====================================================================== */

struct ref_entry {
	char *rel;
	char kind;
	unsigned int mode;
	uint64_t size;
	char data_sha[65];
	char xattr_sha[65];
};

struct ref_list {
	struct ref_entry *items;
	size_t len;
	size_t cap;
};

static void ref_list_free(struct ref_list *l)
{
	size_t i;

	for (i = 0; i < l->len; i++)
		free(l->items[i].rel);
	free(l->items);
	l->items = NULL;
	l->len = 0;
	l->cap = 0;
}

static bool ref_list_push(struct ref_list *l, const struct ref_entry *e)
{
	if (l->len == l->cap) {
		size_t ncap = l->cap ? l->cap * 2 : 128;
		struct ref_entry *n = realloc(l->items, ncap * sizeof(*n));
		if (!n)
			return false;
		l->items = n;
		l->cap = ncap;
	}
	l->items[l->len++] = *e;
	return true;
}

static int cmp_ref_entry(const void *a, const void *b)
{
	const struct ref_entry *ea = a;
	const struct ref_entry *eb = b;

	return strcmp(ea->rel, eb->rel);
}

static int cmp_cstr_ptr(const void *a, const void *b)
{
	const char *const *sa = a;
	const char *const *sb = b;

	return strcmp(*sa, *sb);
}

static const struct ref_entry *ref_list_find(const struct ref_list *l,
					     const char *rel)
{
	size_t lo = 0;
	size_t hi = l->len;

	while (lo < hi) {
		size_t mid = lo + (hi - lo) / 2;
		int c = strcmp(l->items[mid].rel, rel);
		if (c == 0)
			return &l->items[mid];
		if (c < 0)
			lo = mid + 1;
		else
			hi = mid;
	}
	return NULL;
}

static char mode_kind(mode_t m)
{
	if (S_ISREG(m))
		return 'f';
	if (S_ISDIR(m))
		return 'd';
	if (S_ISLNK(m))
		return 'l';
	return 'o';
}

/*
 * Only compare namespaces identically readable by unprivileged host FUSE and
 * VM root (user.*, nex.*, system.posix_acl_*).
 */
static bool xattr_name_included(const char *name)
{
	return strncmp(name, "user.", 5) == 0 ||
	       strncmp(name, "nex.", 4) == 0 ||
	       strncmp(name, "system.posix_acl_", 17) == 0;
}

/*
 * Returns 0 on success (writes hex or "-" into out_hex), or -errno on error.
 */
static int hash_xattrs(const char *path, char out_hex[65])
{
	ssize_t list_sz;
	char *list_buf = NULL;
	const char **names = NULL;
	size_t n_names = 0;
	size_t names_cap = 0;
	size_t off;
	struct sha256_ctx ctx;
	int ret = 0;

	list_sz = llistxattr(path, NULL, 0);
	if (list_sz < 0) {
		if (errno == ENOTSUP || errno == EOPNOTSUPP || errno == ENODATA) {
			strcpy(out_hex, "-");
			return 0;
		}
		return -errno;
	}
	if (list_sz == 0) {
		strcpy(out_hex, "-");
		return 0;
	}
	list_buf = malloc((size_t)list_sz + 1);
	if (!list_buf)
		return -ENOMEM;
	list_sz = llistxattr(path, list_buf, (size_t)list_sz);
	if (list_sz < 0) {
		ret = -errno;
		goto out;
	}
	list_buf[list_sz] = '\0';

	off = 0;
	while (off < (size_t)list_sz) {
		const char *nm = list_buf + off;
		size_t nlen = strlen(nm);

		if (nlen > 0 && xattr_name_included(nm)) {
			if (n_names == names_cap) {
				size_t nc = names_cap ? names_cap * 2 : 16;
				const char **nn = realloc(names, nc * sizeof(*nn));
				if (!nn) {
					ret = -ENOMEM;
					goto out;
				}
				names = nn;
				names_cap = nc;
			}
			names[n_names++] = nm;
		}
		off += nlen + 1;
	}

	if (n_names == 0) {
		strcpy(out_hex, "-");
		goto out;
	}

	qsort(names, n_names, sizeof(*names), cmp_cstr_ptr);
	sha256_init(&ctx);
	for (size_t i = 0; i < n_names; i++) {
		ssize_t vsz = lgetxattr(path, names[i], NULL, 0);
		uint8_t len_le[8];
		uint64_t ulen;

		if (vsz < 0) {
			ret = -errno;
			goto out;
		}
		sha256_update(&ctx, names[i], strlen(names[i]) + 1);
		ulen = (uint64_t)vsz;
		for (int b = 0; b < 8; b++)
			len_le[b] = (uint8_t)(ulen >> (b * 8));
		sha256_update(&ctx, len_le, 8);
		if (vsz > 0) {
			uint8_t *vbuf = malloc((size_t)vsz);
			ssize_t got;
			if (!vbuf) {
				ret = -ENOMEM;
				goto out;
			}
			got = lgetxattr(path, names[i], vbuf, (size_t)vsz);
			if (got < 0) {
				ret = -errno;
				free(vbuf);
				goto out;
			}
			sha256_update(&ctx, vbuf, (size_t)got);
			free(vbuf);
		}
	}
	sha256_final_hex(&ctx, out_hex);

out:
	free(names);
	free(list_buf);
	return ret;
}

/*
 * Read an entire file into SHA-256. If drop_before is true, calls
 * posix_fadvise(DONTNEED) before reading to force cold reads.
 * Returns 0 on success (sets *out_bytes), or -errno on error.
 */
static int hash_file_stream(const char *path, bool drop_before,
			    size_t chunk_sz, char out_hex[65],
			    uint64_t *out_bytes)
{
	int fd = open(path, O_RDONLY);
	uint8_t *buf;
	struct sha256_ctx ctx;
	uint64_t total = 0;
	int ret = 0;

	if (fd < 0)
		return -errno;
	if (drop_before)
		(void)posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED);
	buf = malloc(chunk_sz);
	if (!buf) {
		close(fd);
		return -ENOMEM;
	}
	sha256_init(&ctx);
	for (;;) {
		ssize_t n = read(fd, buf, chunk_sz);
		if (n < 0) {
			if (errno == EINTR)
				continue;
			ret = -errno;
			break;
		}
		if (n == 0)
			break;
		sha256_update(&ctx, buf, (size_t)n);
		total += (uint64_t)n;
	}
	free(buf);
	close(fd);
	if (ret == 0) {
		sha256_final_hex(&ctx, out_hex);
		if (out_bytes)
			*out_bytes = total;
	}
	return ret;
}

/*
 * Returns 0 on success, or -errno on error.
 */
static int hash_symlink(const char *path, char out_hex[65], uint64_t *out_len)
{
	char buf[4096];
	ssize_t n = readlink(path, buf, sizeof(buf));
	struct sha256_ctx ctx;

	if (n < 0)
		return -errno;
	sha256_init(&ctx);
	sha256_update(&ctx, buf, (size_t)n);
	sha256_final_hex(&ctx, out_hex);
	if (out_len)
		*out_len = (uint64_t)n;
	return 0;
}

static int walk_ref_dir(const char *root, const char *rel_dir,
			struct ref_list *out)
{
	char dir_path[PATH_MAX];
	DIR *dp;
	struct dirent *de;
	char **names = NULL;
	size_t n_names = 0, cap = 0;
	int ret = 0;

	if (rel_dir[0] == '\0') {
		if (strlen(root) >= sizeof(dir_path))
			return -ENAMETOOLONG;
		strcpy(dir_path, root);
	} else if (!join_path(dir_path, sizeof(dir_path), root, rel_dir)) {
		return -ENAMETOOLONG;
	}

	dp = opendir(dir_path);
	if (!dp)
		return -errno;
	for (;;) {
		errno = 0;
		de = readdir(dp);
		if (!de) {
			if (errno != 0)
				ret = -errno;
			break;
		}
		if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0)
			continue;
		if (n_names == cap) {
			size_t nc = cap ? cap * 2 : 64;
			char **nn = realloc(names, nc * sizeof(*nn));
			if (!nn) {
				ret = -ENOMEM;
				break;
			}
			names = nn;
			cap = nc;
		}
		names[n_names] = strdup(de->d_name);
		if (!names[n_names]) {
			ret = -ENOMEM;
			break;
		}
		n_names++;
	}
	closedir(dp);
	if (ret != 0)
		goto out;

	qsort(names, n_names, sizeof(*names), cmp_cstr_ptr);

	for (size_t i = 0; i < n_names; i++) {
		char child_rel[PATH_MAX];
		char full[PATH_MAX];
		struct stat st;
		struct ref_entry e;

		if (rel_dir[0] == '\0') {
			if (strlen(names[i]) >= sizeof(child_rel)) {
				ret = -ENAMETOOLONG;
				goto out;
			}
			strcpy(child_rel, names[i]);
		} else if (!join_path(child_rel, sizeof(child_rel), rel_dir, names[i])) {
			ret = -ENAMETOOLONG;
			goto out;
		}
		if (!join_path(full, sizeof(full), root, child_rel)) {
			ret = -ENAMETOOLONG;
			goto out;
		}
		if (lstat(full, &st) != 0) {
			ret = -errno;
			goto out;
		}

		memset(&e, 0, sizeof(e));
		e.rel = strdup(child_rel);
		if (!e.rel) {
			ret = -ENOMEM;
			goto out;
		}
		e.kind = mode_kind(st.st_mode);
		e.mode = (unsigned int)(st.st_mode & 07777U);
		e.size = 0;
		strcpy(e.data_sha, "-");
		strcpy(e.xattr_sha, "-");

		if (e.kind == 'f') {
			uint64_t bytes = 0;
			ret = hash_file_stream(full, false, 65536, e.data_sha, &bytes);
			if (ret != 0) {
				free(e.rel);
				goto out;
			}
			e.size = bytes;
		} else if (e.kind == 'l') {
			uint64_t lsz = 0;
			ret = hash_symlink(full, e.data_sha, &lsz);
			if (ret != 0) {
				free(e.rel);
				goto out;
			}
			e.size = lsz;
		}

		ret = hash_xattrs(full, e.xattr_sha);
		if (ret != 0) {
			free(e.rel);
			goto out;
		}

		if (!ref_list_push(out, &e)) {
			free(e.rel);
			ret = -ENOMEM;
			goto out;
		}

		if (e.kind == 'd') {
			ret = walk_ref_dir(root, child_rel, out);
			if (ret != 0)
				goto out;
		}
	}

out:
	for (size_t i = 0; i < n_names; i++)
		free(names[i]);
	free(names);
	return ret;
}

static int cmd_ref(const char *root)
{
	struct ref_list list = { 0 };
	int rc = walk_ref_dir(root, "", &list);

	if (rc != 0) {
		fprintf(stderr, "ref walk %s failed: %s\n", root, strerror(-rc));
		ref_list_free(&list);
		return 1;
	}
	qsort(list.items, list.len, sizeof(*list.items), cmp_ref_entry);
	for (size_t i = 0; i < list.len; i++) {
		const struct ref_entry *e = &list.items[i];
		printf("%s\t%c\t%04o\t%" PRIu64 "\t%s\t%s\n",
		       e->rel, e->kind, e->mode, e->size,
		       e->data_sha, e->xattr_sha);
	}
	ref_list_free(&list);
	return 0;
}

static bool load_ref_tsv(const char *path, struct ref_list *out)
{
	FILE *fp = fopen(path, "r");
	char line[PATH_MAX + 256];

	if (!fp) {
		fprintf(stderr, "open ref %s failed: %s\n", path, strerror(errno));
		return false;
	}
	while (fgets(line, sizeof(line), fp) != NULL) {
		size_t len = strlen(line);
		char *p1, *p2, *p3, *p4, *p5;
		struct ref_entry e;

		while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r'))
			line[--len] = '\0';
		if (len == 0)
			continue;

		p1 = strchr(line, '\t');
		if (!p1)
			goto bad;
		*p1++ = '\0';
		p2 = strchr(p1, '\t');
		if (!p2)
			goto bad;
		*p2++ = '\0';
		p3 = strchr(p2, '\t');
		if (!p3)
			goto bad;
		*p3++ = '\0';
		p4 = strchr(p3, '\t');
		if (!p4)
			goto bad;
		*p4++ = '\0';
		p5 = strchr(p4, '\t');
		if (!p5)
			goto bad;
		*p5++ = '\0';

		if (strlen(p1) != 1 || strlen(p4) >= sizeof(e.data_sha) ||
		    strlen(p5) >= sizeof(e.xattr_sha))
			goto bad;

		memset(&e, 0, sizeof(e));
		e.rel = strdup(line);
		if (!e.rel) {
			fclose(fp);
			return false;
		}
		e.kind = p1[0];
		e.mode = (unsigned int)strtoul(p2, NULL, 8);
		e.size = strtoull(p3, NULL, 10);
		strcpy(e.data_sha, p4);
		strcpy(e.xattr_sha, p5);
		if (!ref_list_push(out, &e)) {
			free(e.rel);
			fclose(fp);
			return false;
		}
	}
	fclose(fp);
	qsort(out->items, out->len, sizeof(*out->items), cmp_ref_entry);
	return true;

bad:
	fprintf(stderr, "malformed ref TSV line in %s\n", path);
	fclose(fp);
	return false;
}

/* ======================================================================
 * Strict verification mode (post-stress, zero errors allowed)
 * ====================================================================== */

static int count_tree_entries(const char *root, const char *rel_dir,
			      size_t *count)
{
	char dir_path[PATH_MAX];
	DIR *dp;
	struct dirent *de;
	int ret = 0;

	if (rel_dir[0] == '\0') {
		if (strlen(root) >= sizeof(dir_path))
			return -ENAMETOOLONG;
		strcpy(dir_path, root);
	} else if (!join_path(dir_path, sizeof(dir_path), root, rel_dir)) {
		return -ENAMETOOLONG;
	}

	dp = opendir(dir_path);
	if (!dp)
		return -errno;
	for (;;) {
		char child_rel[PATH_MAX];
		char full[PATH_MAX];
		struct stat st;

		errno = 0;
		de = readdir(dp);
		if (!de) {
			if (errno != 0)
				ret = -errno;
			break;
		}
		if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0)
			continue;
		if (rel_dir[0] == '\0') {
			if (strlen(de->d_name) >= sizeof(child_rel)) {
				ret = -ENAMETOOLONG;
				break;
			}
			strcpy(child_rel, de->d_name);
		} else if (!join_path(child_rel, sizeof(child_rel), rel_dir, de->d_name)) {
			ret = -ENAMETOOLONG;
			break;
		}
		if (!join_path(full, sizeof(full), root, child_rel)) {
			ret = -ENAMETOOLONG;
			break;
		}
		if (lstat(full, &st) != 0) {
			ret = -errno;
			break;
		}
		(*count)++;
		if (S_ISDIR(st.st_mode)) {
			ret = count_tree_entries(root, child_rel, count);
			if (ret != 0)
				break;
		}
	}
	closedir(dp);
	return ret;
}

static int cmd_verify(const char *mnt, const char *ref_path)
{
	struct ref_list ref = { 0 };
	size_t files = 0, walked = 0;
	uint64_t total_bytes = 0;
	int rc;

	if (!load_ref_tsv(ref_path, &ref)) {
		ref_list_free(&ref);
		return 1;
	}
	rc = count_tree_entries(mnt, "", &walked);
	if (rc != 0) {
		fprintf(stderr, "verify tree walk %s failed: %s\n", mnt, strerror(-rc));
		ref_list_free(&ref);
		return 1;
	}
	if (walked != ref.len) {
		fprintf(stderr, "verify entry count mismatch on %s: got %zu want %zu\n",
			mnt, walked, ref.len);
		ref_list_free(&ref);
		return 1;
	}

	for (size_t i = 0; i < ref.len; i++) {
		const struct ref_entry *e = &ref.items[i];
		char full[PATH_MAX];
		struct statx stx;
		char sha[65];

		if (!join_path(full, sizeof(full), mnt, e->rel)) {
			fprintf(stderr, "verify path too long: %s\n", e->rel);
			ref_list_free(&ref);
			return 1;
		}
		memset(&stx, 0, sizeof(stx));
		if (statx(AT_FDCWD, full, AT_SYMLINK_NOFOLLOW,
			  STATX_BASIC_STATS | STATX_BTIME, &stx) != 0) {
			fprintf(stderr, "verify statx %s failed: %s\n", full, strerror(errno));
			ref_list_free(&ref);
			return 1;
		}
		if (mode_kind(stx.stx_mode) != e->kind ||
		    (unsigned int)(stx.stx_mode & 07777U) != e->mode) {
			fprintf(stderr, "verify mode mismatch on %s: got %c/%04o want %c/%04o\n",
				full, mode_kind(stx.stx_mode),
				(unsigned int)(stx.stx_mode & 07777U), e->kind, e->mode);
			ref_list_free(&ref);
			return 1;
		}
		if (e->kind == 'f') {
			uint64_t bytes = 0;
			if ((uint64_t)stx.stx_size != e->size) {
				fprintf(stderr, "verify size mismatch on %s: got %" PRIu64 " want %" PRIu64 "\n",
					full, (uint64_t)stx.stx_size, e->size);
				ref_list_free(&ref);
				return 1;
			}
			rc = hash_file_stream(full, true, 65536, sha, &bytes);
			if (rc != 0) {
				fprintf(stderr, "verify read %s failed: %s\n", full, strerror(-rc));
				ref_list_free(&ref);
				return 1;
			}
			if (bytes != e->size || strcmp(sha, e->data_sha) != 0) {
				fprintf(stderr, "verify data CORRUPT on %s: got %" PRIu64 "/%s want %" PRIu64 "/%s\n",
					full, bytes, sha, e->size, e->data_sha);
				ref_list_free(&ref);
				return 1;
			}
			files++;
			total_bytes += bytes;
		} else if (e->kind == 'l') {
			uint64_t lsz = 0;
			rc = hash_symlink(full, sha, &lsz);
			if (rc != 0) {
				fprintf(stderr, "verify readlink %s failed: %s\n", full, strerror(-rc));
				ref_list_free(&ref);
				return 1;
			}
			if (lsz != e->size || strcmp(sha, e->data_sha) != 0) {
				fprintf(stderr, "verify symlink CORRUPT on %s\n", full);
				ref_list_free(&ref);
				return 1;
			}
		}
		rc = hash_xattrs(full, sha);
		if (rc != 0) {
			fprintf(stderr, "verify xattr %s failed: %s\n", full, strerror(-rc));
			ref_list_free(&ref);
			return 1;
		}
		if (strcmp(sha, e->xattr_sha) != 0) {
			fprintf(stderr, "verify xattr CORRUPT on %s: got %s want %s\n",
				full, sha, e->xattr_sha);
			ref_list_free(&ref);
			return 1;
		}
	}

	printf("VERIFY-OK mount=%s entries=%zu files=%zu bytes=%" PRIu64 "\n",
	       mnt, ref.len, files, total_bytes);
	ref_list_free(&ref);
	return 0;
}

/* ======================================================================
 * Shared stats and concurrent stress workers
 * ====================================================================== */

struct shared_state {
	volatile int stop;
	uint64_t ops_ok[4];
	uint64_t bytes_read[4];
	uint64_t enomem_eio[4];
	uint64_t corrupt[4];
	uint64_t unexpected[4];
	uint64_t drop_caches;
	uint64_t hog_cycles;
	uint64_t hog_oom_kills;
	uint64_t hog_enomems;
	uint64_t hog_peak_mb;
};

static bool check_entry_file(const char *mnt, const struct ref_entry *e,
			     size_t chunk_sz, uint64_t *ok, uint64_t *bytes,
			     uint64_t *mem_err, uint64_t *corrupt,
			     uint64_t *unexp)
{
	char full[PATH_MAX];
	char sha[65];
	uint64_t got_bytes = 0;
	int rc;

	if (!join_path(full, sizeof(full), mnt, e->rel))
		return false;
	rc = hash_file_stream(full, true, chunk_sz, sha, &got_bytes);
	if (rc < 0) {
		if (is_mem_err(-rc)) {
			(*mem_err)++;
		} else {
			(*unexp)++;
			fprintf(stderr, "UNEXPECTED read %s: errno=%d (%s)\n",
				full, -rc, strerror(-rc));
		}
		return false;
	}
	if (got_bytes != e->size || strcmp(sha, e->data_sha) != 0) {
		(*corrupt)++;
		fprintf(stderr, "CORRUPT read %s: got %" PRIu64 "/%s want %" PRIu64 "/%s\n",
			full, got_bytes, sha, e->size, e->data_sha);
		return false;
	}
	(*ok)++;
	(*bytes) += got_bytes;
	return true;
}

/*
 * Worker 0 & 3: cold regular-file checksum readers (forward and reverse).
 */
static void run_file_reader_worker(struct shared_state *st, int slot,
				   const char *mnt_a, const struct ref_list *ref_a,
				   const char *mnt_b, const struct ref_list *ref_b,
				   bool reverse)
{
	unsigned int round = 0;

	while (!__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE)) {
		const char *mnt = (round & 1U) ? mnt_b : mnt_a;
		const struct ref_list *ref = (round & 1U) ? ref_b : ref_a;
		size_t chunk = (round % 3U == 0) ? 4096U : 65536U;

		for (size_t idx = 0; idx < ref->len; idx++) {
			size_t i = reverse ? (ref->len - 1 - idx) : idx;
			const struct ref_entry *e = &ref->items[i];

			if (__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE))
				break;
			if (e->kind != 'f')
				continue;
			(void)check_entry_file(mnt, e, chunk,
					       &st->ops_ok[slot],
					       &st->bytes_read[slot],
					       &st->enomem_eio[slot],
					       &st->corrupt[slot],
					       &st->unexpected[slot]);
		}
		round++;
	}
}

/*
 * Recursive ls -lR + statx + readlink verifier (Worker 1).
 */
static void walk_verify_dir(struct shared_state *st, int slot,
			    const char *mnt, const char *rel_dir,
			    const struct ref_list *ref)
{
	char dir_path[PATH_MAX];
	DIR *dp;
	struct dirent *de;

	if (__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE))
		return;
	if (rel_dir[0] == '\0') {
		if (strlen(mnt) >= sizeof(dir_path))
			return;
		strcpy(dir_path, mnt);
	} else if (!join_path(dir_path, sizeof(dir_path), mnt, rel_dir)) {
		return;
	}

	dp = opendir(dir_path);
	if (!dp) {
		if (is_mem_err(errno))
			st->enomem_eio[slot]++;
		else {
			st->unexpected[slot]++;
			fprintf(stderr, "UNEXPECTED opendir %s: errno=%d (%s)\n",
				dir_path, errno, strerror(errno));
		}
		return;
	}
	st->ops_ok[slot]++;

	for (;;) {
		char child_rel[PATH_MAX];
		char full[PATH_MAX];
		struct statx stx;
		const struct ref_entry *e;

		if (__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE))
			break;
		errno = 0;
		de = readdir(dp);
		if (!de) {
			if (errno != 0) {
				if (is_mem_err(errno))
					st->enomem_eio[slot]++;
				else {
					st->unexpected[slot]++;
					fprintf(stderr, "UNEXPECTED readdir %s: errno=%d (%s)\n",
						dir_path, errno, strerror(errno));
				}
			}
			break;
		}
		if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0)
			continue;
		if (rel_dir[0] == '\0') {
			if (strlen(de->d_name) >= sizeof(child_rel))
				continue;
			strcpy(child_rel, de->d_name);
		} else if (!join_path(child_rel, sizeof(child_rel), rel_dir, de->d_name)) {
			continue;
		}
		if (!join_path(full, sizeof(full), mnt, child_rel))
			continue;

		e = ref_list_find(ref, child_rel);
		if (!e) {
			st->corrupt[slot]++;
			fprintf(stderr, "CORRUPT unexpected dirent %s\n", full);
			continue;
		}

		memset(&stx, 0, sizeof(stx));
		if (statx(AT_FDCWD, full, AT_SYMLINK_NOFOLLOW,
			  STATX_BASIC_STATS | STATX_BTIME, &stx) != 0) {
			if (is_mem_err(errno))
				st->enomem_eio[slot]++;
			else {
				st->unexpected[slot]++;
				fprintf(stderr, "UNEXPECTED statx %s: errno=%d (%s)\n",
					full, errno, strerror(errno));
			}
			continue;
		}
		if (mode_kind(stx.stx_mode) != e->kind ||
		    (unsigned int)(stx.stx_mode & 07777U) != e->mode ||
		    (e->kind == 'f' && (uint64_t)stx.stx_size != e->size)) {
			st->corrupt[slot]++;
			fprintf(stderr, "CORRUPT statx %s\n", full);
			continue;
		}
		st->ops_ok[slot]++;

		if (e->kind == 'l') {
			char sha[65];
			uint64_t lsz = 0;
			int rc = hash_symlink(full, sha, &lsz);
			if (rc < 0) {
				if (is_mem_err(-rc))
					st->enomem_eio[slot]++;
				else {
					st->unexpected[slot]++;
					fprintf(stderr, "UNEXPECTED readlink %s: errno=%d (%s)\n",
						full, -rc, strerror(-rc));
				}
			} else if (lsz != e->size || strcmp(sha, e->data_sha) != 0) {
				st->corrupt[slot]++;
				fprintf(stderr, "CORRUPT readlink %s\n", full);
			} else {
				st->ops_ok[slot]++;
			}
		} else if (e->kind == 'd') {
			walk_verify_dir(st, slot, mnt, child_rel, ref);
		}
	}
	closedir(dp);
}

static void run_tree_worker(struct shared_state *st, int slot,
			    const char *pop_mnt, const struct ref_list *pop_ref,
			    const char *large_mnt, const struct ref_list *large_ref)
{
	while (!__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE)) {
		struct statfs sfs;

		if (statfs(pop_mnt, &sfs) == 0)
			st->ops_ok[slot]++;
		else if (is_mem_err(errno))
			st->enomem_eio[slot]++;
		else
			st->unexpected[slot]++;

		walk_verify_dir(st, slot, pop_mnt, "", pop_ref);
		if (__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE))
			break;

		if (statfs(large_mnt, &sfs) == 0)
			st->ops_ok[slot]++;
		else if (is_mem_err(errno))
			st->enomem_eio[slot]++;
		else
			st->unexpected[slot]++;

		walk_verify_dir(st, slot, large_mnt, "", large_ref);
	}
}

/*
 * Worker 2: getfattr / listxattr / POSIX ACL probe + small-file checksums.
 */
static void run_xattr_worker(struct shared_state *st, int slot,
			     const char *pop_mnt, const struct ref_list *pop_ref,
			     const char *large_mnt, const struct ref_list *large_ref)
{
	unsigned int round = 0;

	while (!__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE)) {
		const char *mnt = (round & 1U) ? pop_mnt : large_mnt;
		const struct ref_list *ref = (round & 1U) ? pop_ref : large_ref;

		for (size_t i = 0; i < ref->len; i++) {
			const struct ref_entry *e = &ref->items[i];
			char full[PATH_MAX];
			char sha[65];
			char acl_buf[256];
			ssize_t acl_rc;
			int rc;

			if (__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE))
				break;
			if (!join_path(full, sizeof(full), mnt, e->rel))
				continue;

			rc = hash_xattrs(full, sha);
			if (rc < 0) {
				if (is_mem_err(-rc))
					st->enomem_eio[slot]++;
				else {
					st->unexpected[slot]++;
					fprintf(stderr, "UNEXPECTED xattr %s: errno=%d (%s)\n",
						full, -rc, strerror(-rc));
				}
			} else if (strcmp(sha, e->xattr_sha) != 0) {
				st->corrupt[slot]++;
				fprintf(stderr, "CORRUPT xattr %s: got %s want %s\n",
					full, sha, e->xattr_sha);
			} else {
				st->ops_ok[slot]++;
			}

			/* Exercise nxfs_get_inode_acl -> kvmalloc(GFP_NOFS). */
			if (e->kind == 'f' || e->kind == 'd') {
				acl_rc = lgetxattr(full, "system.posix_acl_access",
						   acl_buf, sizeof(acl_buf));
				if (acl_rc < 0) {
					if (errno == ENODATA || errno == ERANGE ||
					    errno == EOPNOTSUPP || errno == ENOTSUP) {
						st->ops_ok[slot]++;
					} else if (is_mem_err(errno)) {
						st->enomem_eio[slot]++;
					} else {
						st->unexpected[slot]++;
						fprintf(stderr, "UNEXPECTED acl %s: errno=%d (%s)\n",
							full, errno, strerror(errno));
					}
				} else {
					st->ops_ok[slot]++;
				}
			}

			if (e->kind == 'f' && e->size <= 262144ULL) {
				(void)check_entry_file(mnt, e, 16384,
						       &st->ops_ok[slot],
						       &st->bytes_read[slot],
						       &st->enomem_eio[slot],
						       &st->corrupt[slot],
						       &st->unexpected[slot]);
			}
		}
		round++;
	}
}

/*
 * Continuously drops page, dentry, and inode caches during reads.
 */
static void run_drop_caches_worker(struct shared_state *st)
{
	while (!__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE)) {
		if (write_text_file("/proc/sys/vm/drop_caches", "3\n"))
			st->drop_caches++;
		sleep_ms(60);
	}
}

/*
 * Disposable memory-hog child: allocates 2 MiB anonymous chunks and touches
 * every page until either the OOM edge (push_oom == false) or actual OOM
 * kill / MAP_FAILED (push_oom == true). Runs with comm="nxfs-memhog" and
 * oom_score_adj=1000 so the kernel OOM killer always targets only this child.
 */
static void run_hog_child(bool push_oom, unsigned int cycle)
{
	enum { MAX_CHUNKS = 512, CHUNK_SZ = 2 * 1024 * 1024 };
	void *chunks[MAX_CHUNKS];
	size_t n = 0;

	(void)prctl(PR_SET_NAME, "nxfs-memhog", 0UL, 0UL, 0UL);
	set_oom_score_adj("1000\n");

	while (n < MAX_CHUNKS) {
		uint8_t *p;

		if (!push_oom) {
			uint64_t avail_kb = read_mem_available_kb();
			if (avail_kb > 0 && avail_kb < 12288ULL) {
				/* Hold near the OOM edge briefly, re-dirtying pages. */
				for (size_t j = 0; j < n; j++) {
					uint8_t *q = chunks[j];
					q[0] ^= (uint8_t)cycle;
					q[CHUNK_SZ - 4096] ^= (uint8_t)j;
				}
				sleep_ms(80);
				break;
			}
		}
		p = mmap(NULL, CHUNK_SZ, PROT_READ | PROT_WRITE,
			 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
		if (p == MAP_FAILED) {
			/* Exit code 42 signals clean ENOMEM from mmap. */
			_exit(42);
		}
		for (size_t off = 0; off < CHUNK_SZ; off += 4096)
			p[off] = (uint8_t)((off >> 12) ^ cycle ^ n);
		chunks[n++] = p;
		sleep_ms(4);
	}

	for (size_t j = 0; j < n; j++)
		munmap(chunks[j], CHUNK_SZ);
	_exit(n > 100 ? 100 : (int)n);
}

static void run_hog_supervisor(struct shared_state *st)
{
	unsigned int cycle = 0;

	while (!__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE)) {
		bool push_oom = (cycle % 2U == 1U);
		pid_t pid = fork();

		if (pid < 0) {
			sleep_ms(50);
			continue;
		}
		if (pid == 0)
			run_hog_child(push_oom, cycle);

		for (;;) {
			int wstatus = 0;
			pid_t r = waitpid(pid, &wstatus, WNOHANG);

			if (r == pid) {
				st->hog_cycles++;
				if (WIFSIGNALED(wstatus) && WTERMSIG(wstatus) == SIGKILL) {
					st->hog_oom_kills++;
				} else if (WIFEXITED(wstatus)) {
					int code = WEXITSTATUS(wstatus);
					if (code == 42) {
						st->hog_enomems++;
					} else if ((uint64_t)code * 2ULL > st->hog_peak_mb) {
						st->hog_peak_mb = (uint64_t)code * 2ULL;
					}
				}
				break;
			}
			if (r < 0 && errno != EINTR)
				break;
			if (__atomic_load_n(&st->stop, __ATOMIC_ACQUIRE)) {
				kill(pid, SIGKILL);
				(void)waitpid(pid, &wstatus, 0);
				break;
			}
			sleep_ms(20);
		}
		cycle++;
		sleep_ms(50);
	}
}

static int cmd_stress(const char *pop_mnt, const char *large_mnt,
		      const char *pop_ref_path, const char *large_ref_path,
		      unsigned int secs)
{
	struct ref_list pop_ref = { 0 };
	struct ref_list large_ref = { 0 };
	struct shared_state *st;
	pid_t pids[6];
	int n_pids = 0;
	uint64_t start_ms, end_ms;
	uint64_t tot_ok = 0, tot_bytes = 0, tot_mem = 0, tot_corrupt = 0, tot_unexp = 0;
	int ret = 0;

	set_oom_score_adj("-500\n");

	if (!load_ref_tsv(pop_ref_path, &pop_ref) ||
	    !load_ref_tsv(large_ref_path, &large_ref)) {
		ref_list_free(&pop_ref);
		ref_list_free(&large_ref);
		return 1;
	}

	st = mmap(NULL, sizeof(*st), PROT_READ | PROT_WRITE,
		  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	if (st == MAP_FAILED) {
		fprintf(stderr, "mmap shared state failed: %s\n", strerror(errno));
		ref_list_free(&pop_ref);
		ref_list_free(&large_ref);
		return 1;
	}
	memset(st, 0, sizeof(*st));

	/* 0: large + pop cold file reader (forward) */
	pids[n_pids] = fork();
	if (pids[n_pids] == 0) {
		run_file_reader_worker(st, 0, large_mnt, &large_ref,
				       pop_mnt, &pop_ref, false);
		_exit(0);
	}
	if (pids[n_pids] > 0)
		n_pids++;

	/* 1: recursive ls -lR + statx + readlink + statfs walker */
	pids[n_pids] = fork();
	if (pids[n_pids] == 0) {
		run_tree_worker(st, 1, pop_mnt, &pop_ref, large_mnt, &large_ref);
		_exit(0);
	}
	if (pids[n_pids] > 0)
		n_pids++;

	/* 2: getfattr / listxattr / ACL + small-file reader */
	pids[n_pids] = fork();
	if (pids[n_pids] == 0) {
		run_xattr_worker(st, 2, pop_mnt, &pop_ref, large_mnt, &large_ref);
		_exit(0);
	}
	if (pids[n_pids] > 0)
		n_pids++;

	/* 3: concurrent cold file reader (reverse) */
	pids[n_pids] = fork();
	if (pids[n_pids] == 0) {
		run_file_reader_worker(st, 3, large_mnt, &large_ref,
				       pop_mnt, &pop_ref, true);
		_exit(0);
	}
	if (pids[n_pids] > 0)
		n_pids++;

	/* 4: drop_caches loop */
	pids[n_pids] = fork();
	if (pids[n_pids] == 0) {
		run_drop_caches_worker(st);
		_exit(0);
	}
	if (pids[n_pids] > 0)
		n_pids++;

	/* 5: memory-hog supervisor */
	pids[n_pids] = fork();
	if (pids[n_pids] == 0) {
		run_hog_supervisor(st);
		_exit(0);
	}
	if (pids[n_pids] > 0)
		n_pids++;

	start_ms = mono_ms();
	end_ms = start_ms + (uint64_t)secs * 1000ULL;
	while (mono_ms() < end_ms)
		sleep_ms(100);

	__atomic_store_n(&st->stop, 1, __ATOMIC_RELEASE);
	for (int i = 0; i < n_pids; i++) {
		int wstatus = 0;
		while (waitpid(pids[i], &wstatus, 0) < 0 && errno == EINTR)
			;
		if (!WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != 0) {
			fprintf(stderr, "worker %d exited abnormally (status=0x%x)\n",
				i, wstatus);
			ret = 1;
		}
	}

	for (int i = 0; i < 4; i++) {
		tot_ok += st->ops_ok[i];
		tot_bytes += st->bytes_read[i];
		tot_mem += st->enomem_eio[i];
		tot_corrupt += st->corrupt[i];
		tot_unexp += st->unexpected[i];
	}

	printf("STRESS-SUMMARY duration=%u readers_ok=%" PRIu64 " bytes=%" PRIu64
	       " drop_caches=%" PRIu64 " hog_cycles=%" PRIu64
	       " hog_oom_kills=%" PRIu64 " hog_enomems=%" PRIu64
	       " hog_peak_mb=%" PRIu64 " enomem_eio=%" PRIu64
	       " corrupt=%" PRIu64 " unexpected=%" PRIu64 "\n",
	       secs, tot_ok, tot_bytes, st->drop_caches, st->hog_cycles,
	       st->hog_oom_kills, st->hog_enomems, st->hog_peak_mb,
	       tot_mem, tot_corrupt, tot_unexp);

	if (tot_corrupt != 0 || tot_unexp != 0 || tot_ok == 0 ||
	    st->drop_caches == 0 || st->hog_cycles == 0 || n_pids < 6) {
		ret = 1;
	}

	munmap(st, sizeof(*st));
	ref_list_free(&pop_ref);
	ref_list_free(&large_ref);
	return ret;
}

/* ======================================================================
 * Optional failslab fault injection (CONFIG_FAULT_INJECTION)
 * ====================================================================== */

static int cmd_failslab(const char *pop_mnt, const char *large_mnt,
			const char *pop_ref_path, const char *large_ref_path)
{
	struct ref_list pop_ref = { 0 };
	struct ref_list large_ref = { 0 };
	struct shared_state *st;
	pid_t pid;
	int wstatus = 0;
	int ret = 0;

	if (access("/sys/kernel/debug/failslab/probability", W_OK) != 0) {
		(void)mkdir("/sys/kernel/debug", 0755);
		(void)mount("none", "/sys/kernel/debug", "debugfs", 0, NULL);
	}
	if (access("/sys/kernel/debug/failslab/probability", W_OK) != 0 ||
	    access("/proc/self/make-it-fail", W_OK) != 0) {
		printf("FAILSLAB-STATUS skipped reason=not-available\n");
		return 0;
	}

	if (!load_ref_tsv(pop_ref_path, &pop_ref) ||
	    !load_ref_tsv(large_ref_path, &large_ref)) {
		ref_list_free(&pop_ref);
		ref_list_free(&large_ref);
		return 1;
	}

	st = mmap(NULL, sizeof(*st), PROT_READ | PROT_WRITE,
		  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	if (st == MAP_FAILED) {
		ref_list_free(&pop_ref);
		ref_list_free(&large_ref);
		return 1;
	}
	memset(st, 0, sizeof(*st));

	(void)write_text_file("/sys/kernel/debug/failslab/task-filter", "Y\n");
	(void)write_text_file("/sys/kernel/debug/failslab/verbose", "0\n");
	(void)write_text_file("/sys/kernel/debug/failslab/ignore-gfp-wait", "N\n");
	(void)write_text_file("/sys/kernel/debug/failslab/interval", "1\n");
	(void)write_text_file("/sys/kernel/debug/failslab/space", "0\n");
	(void)write_text_file("/sys/kernel/debug/failslab/times", "500\n");
	(void)write_text_file("/sys/kernel/debug/failslab/probability", "20\n");

	pid = fork();
	if (pid == 0) {
		(void)write_text_file("/proc/self/make-it-fail", "1\n");
		(void)write_text_file("/proc/sys/vm/drop_caches", "3\n");
		walk_verify_dir(st, 0, pop_mnt, "", &pop_ref);
		walk_verify_dir(st, 0, large_mnt, "", &large_ref);
		for (size_t i = 0; i < large_ref.len && i < 64; i++) {
			const struct ref_entry *e = &large_ref.items[i];
			char full[PATH_MAX];
			char sha[65];

			if (!join_path(full, sizeof(full), large_mnt, e->rel))
				continue;
			if (e->kind == 'f') {
				(void)check_entry_file(large_mnt, e, 65536,
						       &st->ops_ok[0],
						       &st->bytes_read[0],
						       &st->enomem_eio[0],
						       &st->corrupt[0],
						       &st->unexpected[0]);
			}
			int rc = hash_xattrs(full, sha);
			if (rc < 0) {
				if (is_mem_err(-rc))
					st->enomem_eio[0]++;
				else
					st->unexpected[0]++;
			} else if (strcmp(sha, e->xattr_sha) != 0) {
				st->corrupt[0]++;
			} else {
				st->ops_ok[0]++;
			}
		}
		_exit(0);
	}

	if (pid > 0) {
		while (waitpid(pid, &wstatus, 0) < 0 && errno == EINTR)
			;
		if (!WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != 0)
			ret = 1;
	} else {
		ret = 1;
	}

	(void)write_text_file("/sys/kernel/debug/failslab/probability", "0\n");
	(void)write_text_file("/sys/kernel/debug/failslab/times", "0\n");
	(void)write_text_file("/sys/kernel/debug/failslab/task-filter", "N\n");

	printf("FAILSLAB-STATUS ran ok=%" PRIu64 " enomem_eio=%" PRIu64
	       " corrupt=%" PRIu64 " unexpected=%" PRIu64 "\n",
	       st->ops_ok[0], st->enomem_eio[0], st->corrupt[0], st->unexpected[0]);
	if (st->corrupt[0] != 0 || st->unexpected[0] != 0)
		ret = 1;

	munmap(st, sizeof(*st));
	ref_list_free(&pop_ref);
	ref_list_free(&large_ref);
	return ret;
}

/* ======================================================================
 * Mount / read / umount loop under live memory pressure
 * ====================================================================== */

static int cmd_remount(const char *dev_a, const char *dev_b,
		       const char *mnt_a, const char *mnt_b,
		       const char *pop_ref_path, const char *large_ref_path,
		       unsigned int rounds)
{
	struct ref_list pop_ref = { 0 };
	struct ref_list large_ref = { 0 };
	struct shared_state *st;
	pid_t drop_pid, hog_pid;
	uint64_t mount_ok = 0, mount_mem = 0, reads_ok = 0;
	uint64_t mem_err = 0, corrupt = 0, unexp = 0;
	int ret = 0;

	set_oom_score_adj("-500\n");
	if (!load_ref_tsv(pop_ref_path, &pop_ref) ||
	    !load_ref_tsv(large_ref_path, &large_ref)) {
		ref_list_free(&pop_ref);
		ref_list_free(&large_ref);
		return 1;
	}

	st = mmap(NULL, sizeof(*st), PROT_READ | PROT_WRITE,
		  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	if (st == MAP_FAILED) {
		ref_list_free(&pop_ref);
		ref_list_free(&large_ref);
		return 1;
	}
	memset(st, 0, sizeof(*st));

	drop_pid = fork();
	if (drop_pid == 0) {
		run_drop_caches_worker(st);
		_exit(0);
	}
	hog_pid = fork();
	if (hog_pid == 0) {
		run_hog_supervisor(st);
		_exit(0);
	}

	for (unsigned int r = 0; r < rounds; r++) {
		const char *devs[2] = { dev_a, dev_b };
		const char *mnts[2] = { mnt_a, mnt_b };
		const struct ref_list *refs[2] = { &pop_ref, &large_ref };

		for (int d = 0; d < 2; d++) {
			if (mount(devs[d], mnts[d], "nxfs", MS_RDONLY, NULL) != 0) {
				if (is_mem_err(errno)) {
					mount_mem++;
				} else {
					unexp++;
					fprintf(stderr, "UNEXPECTED mount %s: errno=%d (%s)\n",
						devs[d], errno, strerror(errno));
				}
				continue;
			}
			mount_ok++;
			size_t checked = 0;
			for (size_t i = 0; i < refs[d]->len && checked < 16; i++) {
				const struct ref_entry *e = &refs[d]->items[i];
				if (e->kind != 'f')
					continue;
				uint64_t dummy_bytes = 0;
				(void)check_entry_file(mnts[d], e, 65536,
						       &reads_ok, &dummy_bytes,
						       &mem_err, &corrupt, &unexp);
				checked++;
			}
			if (umount(mnts[d]) != 0) {
				unexp++;
				fprintf(stderr, "UNEXPECTED umount %s: errno=%d (%s)\n",
					mnts[d], errno, strerror(errno));
			}
		}
	}

	__atomic_store_n(&st->stop, 1, __ATOMIC_RELEASE);
	if (drop_pid > 0) {
		int ws = 0;
		while (waitpid(drop_pid, &ws, 0) < 0 && errno == EINTR)
			;
	}
	if (hog_pid > 0) {
		int ws = 0;
		while (waitpid(hog_pid, &ws, 0) < 0 && errno == EINTR)
			;
	}

	printf("REMOUNT-SUMMARY rounds=%u mount_ok=%" PRIu64
	       " mount_enomem=%" PRIu64 " reads_ok=%" PRIu64
	       " enomem_eio=%" PRIu64 " corrupt=%" PRIu64
	       " unexpected=%" PRIu64 "\n",
	       rounds, mount_ok, mount_mem, reads_ok, mem_err, corrupt, unexp);

	if (corrupt != 0 || unexp != 0 || mount_ok == 0 || reads_ok == 0)
		ret = 1;

	munmap(st, sizeof(*st));
	ref_list_free(&pop_ref);
	ref_list_free(&large_ref);
	return ret;
}

int main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr, "usage: %s <self-test|mount|umount|ref|verify|stress|failslab|remount> ...\n",
			argv[0]);
		return 2;
	}
	if (strcmp(argv[1], "self-test") == 0)
		return cmd_self_test();
	if (strcmp(argv[1], "mount") == 0 && argc == 4) {
		if (mount(argv[2], argv[3], "nxfs", MS_RDONLY, NULL) != 0) {
			fprintf(stderr, "mount %s -> %s failed: %s\n",
				argv[2], argv[3], strerror(errno));
			return 1;
		}
		return 0;
	}
	if (strcmp(argv[1], "umount") == 0 && argc == 3) {
		if (umount(argv[2]) != 0) {
			fprintf(stderr, "umount %s failed: %s\n",
				argv[2], strerror(errno));
			return 1;
		}
		return 0;
	}
	if (strcmp(argv[1], "ref") == 0 && argc == 3)
		return cmd_ref(argv[2]);
	if (strcmp(argv[1], "verify") == 0 && argc == 4)
		return cmd_verify(argv[2], argv[3]);
	if (strcmp(argv[1], "stress") == 0 && argc == 7) {
		unsigned int secs = (unsigned int)strtoul(argv[6], NULL, 10);
		if (secs == 0)
			secs = 15;
		return cmd_stress(argv[2], argv[3], argv[4], argv[5], secs);
	}
	if (strcmp(argv[1], "failslab") == 0 && argc == 6)
		return cmd_failslab(argv[2], argv[3], argv[4], argv[5]);
	if (strcmp(argv[1], "remount") == 0 && argc == 9) {
		unsigned int rounds = (unsigned int)strtoul(argv[8], NULL, 10);
		if (rounds == 0)
			rounds = 4;
		return cmd_remount(argv[2], argv[3], argv[4], argv[5],
				   argv[6], argv[7], rounds);
	}
	fprintf(stderr, "invalid arguments for %s\n", argv[1]);
	return 2;
}
