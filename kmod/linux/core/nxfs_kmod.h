/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */

#ifndef NXFS_KMOD_H
#define NXFS_KMOD_H

#ifdef __KERNEL__
#include <linux/types.h>
typedef u8 nxfs_u8_t;
typedef u32 nxfs_u32_t;
typedef u64 nxfs_u64_t;
typedef s64 nxfs_s64_t;
typedef size_t nxfs_size_t;
typedef ssize_t nxfs_ssize_t;
#else
#include <stddef.h>
#include <stdint.h>
typedef uint8_t nxfs_u8_t;
typedef uint32_t nxfs_u32_t;
typedef uint64_t nxfs_u64_t;
typedef int64_t nxfs_s64_t;
typedef size_t nxfs_size_t;
typedef intptr_t nxfs_ssize_t;
#endif

#define NXFS_K_MAGIC		0x4e584653	/* "NXFS" */
#define NXFS_K_BLOCK_SIZE	4096
#define NXFS_K_MAX_SYMLINK	4095
#define NXFS_K_INODE_IMMUTABLE	(1ULL << 0)
#define NXFS_K_INODE_APPEND	(1ULL << 1)
#define NXFS_K_INODE_COMPRESS	(1ULL << 4)
/* Flags that a version must know to understand what is in the inode. */
#define NXFS_K_INODE_NEEDS	(~0ULL << 32)

#ifdef __cplusplus
extern "C" {
#endif

struct nxfs_k;
struct nxfs_k_send;
struct nxfs_k_check;

struct nxfs_k_attr {
	nxfs_u64_t ino;
	nxfs_u32_t mode;
	nxfs_u32_t nlink;
	nxfs_u32_t uid;
	nxfs_u32_t gid;
	nxfs_u64_t size;
	/* Kernel i_blocks units (512-byte sectors), not 4 KiB filesystem blocks. */
	nxfs_u64_t blocks;
	nxfs_s64_t atime_sec;
	nxfs_u32_t atime_nsec;
	nxfs_s64_t mtime_sec;
	nxfs_u32_t mtime_nsec;
	nxfs_s64_t ctime_sec;
	nxfs_u32_t ctime_nsec;
	nxfs_s64_t btime_sec;
	nxfs_u32_t btime_nsec;
	nxfs_u64_t rdev;
	nxfs_u64_t flags;
};

struct nxfs_k_statfs {
	nxfs_u64_t total_blocks;
	nxfs_u64_t free_blocks;
	nxfs_u64_t available_blocks;
	nxfs_u64_t generation;
	nxfs_u64_t end_block;	/* behind the last block that files can use */
	nxfs_u32_t block_size;
};

/*
 * A subvolume: by its name (not terminated, not empty) or by its number; with
 * neither (NULL, 0) the default one. Both is an error.
 */
struct nxfs_k_subvol {
	const unsigned char *name;
	nxfs_size_t name_len;
	nxfs_u64_t id;
};

/* Mount options passed to nxfs_k_mount_ex() and nxfs_k_remount(). */
#define NXFS_K_MNT_RDONLY		(1U << 0)
#define NXFS_K_MNT_SYNC			(1U << 1)
#define NXFS_K_MNT_DEFER_RECLAIM	(1U << 2)
#define NXFS_K_MNT_NOATIME		(1U << 3)
#define NXFS_K_MNT_STRICTATIME		(1U << 4)
#define NXFS_K_MNT_NODIRATIME		(1U << 5)
#define NXFS_K_MNT_DISCARD		(1U << 6)	/* in each commit */
#define NXFS_K_MNT_COMPRESS		(1U << 7)	/* new data, with LZ4 */

struct nxfs_k_mount_opts {
	nxfs_u32_t flags;
	nxfs_u32_t max_dirty_nodes;
	nxfs_s64_t now_sec;
	nxfs_u32_t now_nsec;
	nxfs_u32_t cache_mib;	/* memory for clean tree nodes; 0: the least */
	/* What to mount; NULL: the default subvolume. Not read by a remount. */
	const struct nxfs_k_subvol *subvol;
};

/* Setattr mask bits for nxfs_k_setattr(). */
#define NXFS_K_ATTR_MODE		(1U << 0)
#define NXFS_K_ATTR_UID			(1U << 1)
#define NXFS_K_ATTR_GID			(1U << 2)
#define NXFS_K_ATTR_SIZE		(1U << 3)
#define NXFS_K_ATTR_ATIME		(1U << 4)
#define NXFS_K_ATTR_MTIME		(1U << 5)
#define NXFS_K_ATTR_CTIME		(1U << 6)
/* Accepted earlier (file times): may use what is kept for deletions. Not with SIZE. */
#define NXFS_K_ATTR_PROMISED		(1U << 7)

/* Flags for nxfs_k_write(): the space was promised when the page got dirty. */
#define NXFS_K_WRITE_PROMISED		(1U << 0)

/* Mode flags for nxfs_k_fallocate() (match Linux FALLOC_FL_* and engine). */
#define NXFS_K_FALLOC_KEEP_SIZE		0x01U
#define NXFS_K_FALLOC_PUNCH_HOLE	0x02U
#define NXFS_K_FALLOC_ZERO_RANGE	0x10U

/*
 * Max bytes per nxfs_k_fallocate() or nxfs_k_clone_range() call, without a hole
 * at the start (nxfs_k_unmapped()).
 */
#define NXFS_K_RANGE_MAX		(16U * 1024U * 1024U)

struct nxfs_k_setattr {
	nxfs_u32_t valid;
	nxfs_u32_t mode;
	nxfs_u32_t uid;
	nxfs_u32_t gid;
	nxfs_u64_t size;
	nxfs_s64_t atime_sec;
	nxfs_u32_t atime_nsec;
	nxfs_s64_t mtime_sec;
	nxfs_u32_t mtime_nsec;
	nxfs_s64_t ctime_sec;
	nxfs_u32_t ctime_nsec;
};

/* Rename flags (match Linux RENAME_* and engine RENAME_*). */
#define NXFS_K_RENAME_NOREPLACE		(1U << 0)
#define NXFS_K_RENAME_EXCHANGE		(1U << 1)
#define NXFS_K_RENAME_WHITEOUT		(1U << 2)

/*
 * Return 1 to continue emitting, 0 to stop (normally a full dir buffer).
 * `next` is the cookie to resume with.
 */
typedef int (*nxfs_k_dir_cb)(void *ctx, nxfs_u64_t ino,
			     const unsigned char *name, nxfs_size_t name_len,
			     nxfs_u8_t type, nxfs_u64_t next);

int nxfs_k_mount(void *dev, nxfs_u64_t nblocks, struct nxfs_k **out);
int nxfs_k_mount_ex(void *dev, nxfs_u64_t nblocks,
		    const struct nxfs_k_mount_opts *opts,
		    struct nxfs_k **out);
int nxfs_k_remount(struct nxfs_k *fs, const struct nxfs_k_mount_opts *opts);
void nxfs_k_umount(struct nxfs_k *fs);
/*
 * Commit any open batch, mark the volume clean, and release `fs`.
 * Always frees `fs` when non-null, even if the clean unmount fails.
 */
int nxfs_k_umount_clean(struct nxfs_k *fs, nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_root(struct nxfs_k *fs, struct nxfs_k_attr *out);
/*
 * Whether @subvol is the one that is mounted: 0 or -EBUSY, or another error if
 * there is none like that. @id: the number of the one that is mounted.
 */
int nxfs_k_same_subvol(struct nxfs_k *fs, const struct nxfs_k_subvol *subvol,
		       nxfs_u64_t *id);
/* A subvolume, as nxfs_ioctl.h gives it to programs (struct nxfs_ioc_subvol). */
struct nxfs_k_subvol_info {
	nxfs_u64_t id;
	nxfs_u64_t parent;
	nxfs_s64_t created_sec;
	nxfs_u32_t created_nsec;
	nxfs_u32_t flags;
	nxfs_u32_t name_len;
	nxfs_u32_t reserved;
	unsigned char name[256];
};
/*
 * Snapshot of the mounted subvolume, committed; @id is its number. No page may
 * be dirty: what was reserved for it may belong to the snapshot then, too.
 */
int nxfs_k_snapshot(struct nxfs_k *fs, const unsigned char *name,
		    nxfs_size_t name_len, _Bool read_only, nxfs_s64_t sec,
		    nxfs_u32_t nsec, nxfs_u64_t *id);
/*
 * Delete a subvolume; nxfs_k_reclaim_step() frees its space. -EBUSY: it is
 * mounted, or being sent. -EINVAL: it is the default one.
 */
int nxfs_k_delete_subvol(struct nxfs_k *fs, nxfs_u64_t id, nxfs_s64_t sec,
			 nxfs_u32_t nsec);
/* Up to @count subvolumes with numbers above @after; @count: how many. */
int nxfs_k_subvols(struct nxfs_k *fs, nxfs_u64_t after,
		   struct nxfs_k_subvol_info *out, nxfs_u32_t *count,
		   nxfs_u64_t *default_id);
/*
 * The stream of the read-only snapshot @id, or of the changes since @parent
 * (0: none). Neither can be deleted (-EBUSY) until nxfs_k_send_end().
 */
int nxfs_k_send_begin(struct nxfs_k *fs, nxfs_u64_t id, nxfs_u64_t parent,
		      _Bool lz4, struct nxfs_k_send **out);
/*
 * The next bytes: up to *@len, which receives how many; 0: complete. -EAGAIN:
 * nothing yet, call again. With any other error, @out receives the path of the
 * file that could not be read (*@len 0: there is none).
 */
int nxfs_k_send_read(struct nxfs_k *fs, struct nxfs_k_send *send,
		     unsigned char *out, nxfs_size_t *len);
void nxfs_k_send_end(struct nxfs_k *fs, struct nxfs_k_send *send);
/*
 * A check of the metadata of the last commit, while the volume is in use.
 * -EBUSY: there is another one already.
 */
int nxfs_k_check_begin(struct nxfs_k *fs, struct nxfs_k_check **out);
/*
 * The next bytes of the report: up to *@len, which receives how many. -EAGAIN:
 * the check goes on, call again. After the last bytes: 0 and none if all is in
 * order, -EUCLEAN with findings, -ENOMEM if memory was short. Without a report:
 * -ENOSPC if writes needed the space that the check had kept, -ECANCELED if the
 * volume has changed so that the check could not go on.
 */
int nxfs_k_check_read(struct nxfs_k *fs, struct nxfs_k_check *check,
		      unsigned char *out, nxfs_size_t *len);
void nxfs_k_check_end(struct nxfs_k *fs, struct nxfs_k_check *check);
int nxfs_k_statfs(struct nxfs_k *fs, struct nxfs_k_statfs *out);
/* The 16 bytes by which users and other programs know the volume. */
int nxfs_k_public_uuid(struct nxfs_k *fs, unsigned char *out);
/* With the name "..": the parent directory; the root is its own. */
int nxfs_k_lookup(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		  const unsigned char *name, nxfs_size_t name_len,
		  struct nxfs_k_attr *out);
int nxfs_k_getattr(struct nxfs_k *fs, nxfs_u64_t ino,
		   struct nxfs_k_attr *out);
/*
 * The same as a part of a change that was accepted: small allocations wait, as
 * in the calls that change something.
 */
int nxfs_k_getattr_changing(struct nxfs_k *fs, nxfs_u64_t ino,
			    struct nxfs_k_attr *out);
nxfs_ssize_t nxfs_k_readdir(struct nxfs_k *fs, nxfs_u64_t dir_ino,
			    nxfs_u64_t cookie, nxfs_k_dir_cb cb, void *ctx);
nxfs_ssize_t nxfs_k_read(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t off,
			 unsigned char *buf, nxfs_size_t len);
/*
 * Where file block `block` is, and the CRC-32C of each block of the run (at
 * most `max`). Returns their number, or 0: use nxfs_k_read(), as also after a
 * checksum that differs (the blocks may be in other use by then).
 */
int nxfs_k_map(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t block,
	       nxfs_u32_t max, nxfs_u64_t *phys, nxfs_u32_t *crcs);
nxfs_ssize_t nxfs_k_readlink(struct nxfs_k *fs, nxfs_u64_t ino,
			     unsigned char *buf, nxfs_size_t len);
nxfs_ssize_t nxfs_k_getxattr(struct nxfs_k *fs, nxfs_u64_t ino,
			     const unsigned char *name, nxfs_size_t name_len,
			     unsigned char *buf, nxfs_size_t size);
/* `trusted`: list trusted.* names too, for the administrator only. */
nxfs_ssize_t nxfs_k_listxattr(struct nxfs_k *fs, nxfs_u64_t ino,
			      unsigned char *buf, nxfs_size_t size,
			      nxfs_u32_t trusted);

/* Metadata, durability, reclaim, and status entry points. */
/* `name` NULL: a file without one, pinned as by nxfs_k_open_pin(). */
int nxfs_k_create(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		  const unsigned char *name, nxfs_size_t name_len,
		  nxfs_u32_t mode, nxfs_u32_t uid, nxfs_u32_t gid,
		  nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);
int nxfs_k_mkdir(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		 const unsigned char *name, nxfs_size_t name_len,
		 nxfs_u32_t mode, nxfs_u32_t uid, nxfs_u32_t gid,
		 nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);
int nxfs_k_mknod(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		 const unsigned char *name, nxfs_size_t name_len,
		 nxfs_u32_t mode, nxfs_u64_t rdev,
		 nxfs_u32_t uid, nxfs_u32_t gid,
		 nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);
int nxfs_k_symlink(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		   const unsigned char *name, nxfs_size_t name_len,
		   const unsigned char *target, nxfs_size_t target_len,
		   nxfs_u32_t uid, nxfs_u32_t gid,
		   nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);
/* `unnamed`: `ino` can be a pinned file without a name. */
int nxfs_k_link(struct nxfs_k *fs, nxfs_u64_t ino,
		nxfs_u64_t new_dir_ino,
		const unsigned char *name, nxfs_size_t name_len, _Bool unnamed,
		nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);
int nxfs_k_unlink(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		  const unsigned char *name, nxfs_size_t name_len,
		  nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_rmdir(struct nxfs_k *fs, nxfs_u64_t dir_ino,
		 const unsigned char *name, nxfs_size_t name_len,
		 nxfs_s64_t sec, nxfs_u32_t nsec);
/* `uid`, `gid`: the owner of a whiteout. */
int nxfs_k_rename(struct nxfs_k *fs,
		  nxfs_u64_t old_dir, const unsigned char *old_name,
		  nxfs_size_t old_len,
		  nxfs_u64_t new_dir, const unsigned char *new_name,
		  nxfs_size_t new_len,
		  nxfs_u32_t flags, nxfs_u32_t uid, nxfs_u32_t gid,
		  nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_setattr(struct nxfs_k *fs, nxfs_u64_t ino,
		   const struct nxfs_k_setattr *req,
		   nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);
int nxfs_k_fsync(struct nxfs_k *fs, nxfs_u64_t ino,
		 nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_open_pin(struct nxfs_k *fs, nxfs_u64_t ino);
int nxfs_k_release_pin(struct nxfs_k *fs, nxfs_u64_t ino,
		       nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_commit_batch(struct nxfs_k *fs, nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_reclaim_step(struct nxfs_k *fs, nxfs_u64_t budget, nxfs_u32_t roomy,
			nxfs_s64_t sec, nxfs_u32_t nsec, int *more_pending);
int nxfs_k_is_aborted(struct nxfs_k *fs);
/*
 * Drop the open batch, or commit it first (@commit), and refuse every change
 * from here on, as after a failed commit. 0, or -errno of the commit.
 */
int nxfs_k_shut_down(struct nxfs_k *fs, _Bool commit, nxfs_s64_t sec,
		     nxfs_u32_t nsec);
/*
 * Tell the device about free blocks of [@from, @to), in runs of at least @min.
 * One call does a limited part of it. @next: where the next one has to go on
 * (@to or more: nothing is left). @blocks: how many were told in this call.
 */
int nxfs_k_trim(struct nxfs_k *fs, nxfs_u64_t from, nxfs_u64_t to,
		nxfs_u64_t min, nxfs_u64_t *next, nxfs_u64_t *blocks);
/*
 * With the option "discard": tell the device about at most @ranges runs of
 * blocks that commits have freed. @left: how many runs still wait.
 */
int nxfs_k_discard_some(struct nxfs_k *fs, nxfs_u32_t ranges,
			nxfs_u64_t *left);
/* Whether a call has panicked: every later one but this fails with -EIO. */
_Bool nxfs_k_is_dead(struct nxfs_k *fs);
int nxfs_k_avail_blocks(struct nxfs_k *fs, nxfs_u64_t *out_avail);

/*
 * Write one run of file data (at most 16 MiB), all or nothing; the size grows
 * to the end of the run if that is larger. `times` may be NULL or set the
 * three times in the same transaction. Returns 0 or -errno.
 */
int nxfs_k_write(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t off,
		 const unsigned char *buf, nxfs_size_t len,
		 const struct nxfs_k_setattr *times, nxfs_u32_t flags,
		 nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out);

struct nxfs_k_piece {
	nxfs_u64_t off;
	nxfs_u64_t len;
};

/*
 * nxfs_k_write() for @nr pieces of the file, in ascending order and without overlap.
 * Their data is in @buf, one behind the other, @len bytes. Writes the first ones, at
 * least one, as many as go together: all of these or none. Their number goes to
 * @done; the caller goes on behind them. An error is one of the first piece.
 */
int nxfs_k_write_pieces(struct nxfs_k *fs, nxfs_u64_t ino,
			const struct nxfs_k_piece *pieces, nxfs_u32_t nr,
			const unsigned char *buf, nxfs_size_t len,
			const struct nxfs_k_setattr *times, nxfs_u32_t flags,
			nxfs_s64_t sec, nxfs_u32_t nsec, struct nxfs_k_attr *out,
			nxfs_u32_t *done);
/*
 * Preallocate, punch or zero at most NXFS_K_RANGE_MAX bytes; mode is made of
 * NXFS_K_FALLOC_*. out may be NULL. For a punch, the bytes that
 * nxfs_k_unmapped() returns for the range come on top.
 */
int nxfs_k_fallocate(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u32_t mode,
		     nxfs_u64_t off, nxfs_u64_t len, nxfs_s64_t sec,
		     nxfs_u32_t nsec, struct nxfs_k_attr *out);
/*
 * Set and clear NXFS_K_INODE_COMPRESS (what is written to a regular file from
 * now on; what it has stays as it is), and NXFS_K_INODE_IMMUTABLE and _APPEND
 * (of a regular file or directory; the caller obeys them). out may be NULL.
 */
int nxfs_k_set_flags(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t set,
		     nxfs_u64_t clear, nxfs_s64_t sec, nxfs_u32_t nsec,
		     struct nxfs_k_attr *out);
/*
 * How many of the len bytes behind off come before the first extent of the
 * file, whether that has data or is preallocated. 0 if off is inside a block.
 */
int nxfs_k_unmapped(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t off,
		    nxfs_u64_t len, nxfs_u64_t *out);
/*
 * The next data (hole 0) or hole (hole 1) at or behind off; -ENXIO if there is
 * none before the end of the file.
 */
int nxfs_k_seek(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t off,
		nxfs_u32_t hole, nxfs_u64_t *out);
/* A run of a file on the device, in bytes. @flags: FIEMAP_EXTENT_* of Linux. */
struct nxfs_k_run {
	nxfs_u64_t start;
	nxfs_u64_t len;
	nxfs_u64_t device;
	nxfs_u32_t flags;
	nxfs_u32_t reserved;
};
/* The first run that ends behind @off. 1, 0 if only holes follow, or -errno. */
int nxfs_k_next_run(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t off,
		    struct nxfs_k_run *out);
/*
 * 1 if a write goes only to blocks that nxfs_k_fallocate() has reserved, 0 if
 * not, or an error. It may use NXFS_K_WRITE_PROMISED then.
 */
int nxfs_k_write_is_reserved(struct nxfs_k *fs, nxfs_u64_t ino, nxfs_u64_t off,
			     nxfs_u64_t len);
/*
 * Clone at most NXFS_K_RANGE_MAX bytes behind the hole that both files have at
 * the start; what cannot be shared is copied. *cloned: how many it were, also fewer than asked for. out may be NULL.
 */
int nxfs_k_clone_range(struct nxfs_k *fs, nxfs_u64_t src_ino,
		       nxfs_u64_t src_off, nxfs_u64_t dst_ino,
		       nxfs_u64_t dst_off, nxfs_u64_t len, nxfs_s64_t sec,
		       nxfs_u32_t nsec, nxfs_u64_t *cloned,
		       struct nxfs_k_attr *out);
/*
 * Let dst share the blocks of src where both have the same data, at most
 * NXFS_K_RANGE_MAX bytes. The core compares the checksums. *done: the bytes that are
 * shared now, or cannot be; 0: the data differs. No time of dst changes.
 */
int nxfs_k_dedupe_range(struct nxfs_k *fs, nxfs_u64_t src_ino,
			nxfs_u64_t src_off, nxfs_u64_t dst_ino,
			nxfs_u64_t dst_off, nxfs_u64_t len, nxfs_s64_t sec,
			nxfs_u32_t nsec, nxfs_u64_t *done,
			struct nxfs_k_attr *out);
/*
 * ACLs (as xattrs) for the next nxfs_k_create, _mkdir, _mknod or _setattr (not
 * of the size), which stores them in the same transaction, or drops them if it
 * fails. NULL: as it is. Length 0: none any more.
 */
int nxfs_k_next_acls(struct nxfs_k *fs,
		     const unsigned char *access, nxfs_size_t access_len,
		     const unsigned char *def, nxfs_size_t def_len);
struct nxfs_k_xattr {
	const unsigned char *name;
	nxfs_size_t name_len;
	const unsigned char *value;	/* may be NULL when value_len == 0 */
	nxfs_size_t value_len;
};
/*
 * Initial security.* attributes for the next nxfs_k_create, _mkdir, _mknod or
 * _symlink, or for the whiteout of the next nxfs_k_rename. They are stored in
 * the same transaction (as are any ACLs from nxfs_k_next_acls), or dropped if it
 * fails. Replaces any list staged earlier.
 */
int nxfs_k_next_xattrs(struct nxfs_k *fs, const struct nxfs_k_xattr *xattrs,
		       nxfs_size_t count);
/* Only user.*, trusted.* and security.*; flags as in setxattr(2). */
int nxfs_k_setxattr(struct nxfs_k *fs, nxfs_u64_t ino,
		    const unsigned char *name, nxfs_size_t name_len,
		    const unsigned char *value, nxfs_size_t len,
		    nxfs_u32_t flags, nxfs_s64_t sec, nxfs_u32_t nsec);
int nxfs_k_removexattr(struct nxfs_k *fs, nxfs_u64_t ino,
		       const unsigned char *name, nxfs_size_t name_len,
		       nxfs_s64_t sec, nxfs_u32_t nsec);
/*
 * Blocks that writes still to come can count on: a low estimate while a batch
 * is open, exact after nxfs_k_commit_batch().
 */
nxfs_u64_t nxfs_k_room(struct nxfs_k *fs);

/* A bad block that a call has met. */
struct nxfs_k_fault {
	nxfs_u64_t block;
	nxfs_u64_t tree;	/* it is a node of this tree; 0: data of a file */
	int error;		/* -EIO: it cannot be read; -EUCLEAN: damaged */
};

/*
 * The next one that was not given out yet, each block once. Returns 1, or 0 if
 * there is none. Allocates nothing and reads nothing.
 */
int nxfs_k_take_fault(struct nxfs_k *fs, struct nxfs_k_fault *out);
/* Clean nodes currently held in the node cache. Allocates nothing. */
nxfs_size_t nxfs_k_cache_nodes(struct nxfs_k *fs);
/*
 * Evict up to `nr` clean nodes from the node cache without allocating or
 * doing I/O; never drops uncommitted nodes. Returns how many were evicted,
 * and writes the remaining count to `*left` if non-null.
 */
nxfs_size_t nxfs_k_shrink_cache(struct nxfs_k *fs, nxfs_size_t nr,
				nxfs_size_t *left);

/* Flags for nxfs_c_write_block / nxfs_c_write_blocks. */
#define NXFS_C_WRITE_META	(1U << 0)

/*
 * Upper bound on a single __GFP_NOFAIL allocation inside a changing core call.
 * Requests larger than this stay fallible even in changing context. The lists
 * of a batch stay below it: see MAX_BATCH_EVENTS in the core.
 */
#define NXFS_NOFAIL_MAX_ALLOC	(4U * 1024U * 1024U)

/* Allocation context values passed to nxfs_c_enter_ctx(). */
#define NXFS_CTX_READONLY	0U
#define NXFS_CTX_CHANGING	1U

/* C-side functions supplied by nxfs_shim.c. */
int nxfs_c_read_block(void *dev, nxfs_u64_t block, unsigned char *buf);
int nxfs_c_read_blocks(void *dev, nxfs_u64_t start, nxfs_size_t count,
			unsigned char *buf);
/* A hint: this block is likely to be read soon with nxfs_c_read_block(). */
void nxfs_c_read_early(void *dev, nxfs_u64_t block);
int nxfs_c_write_block(void *dev, nxfs_u64_t block,
		       const unsigned char *buf, unsigned int flags);
int nxfs_c_write_blocks(void *dev, nxfs_u64_t start, nxfs_size_t count,
			const unsigned char *buf, unsigned int flags);
int nxfs_c_flush(void *dev);
int nxfs_c_discard(void *dev, nxfs_u64_t start, nxfs_u64_t count);
/* The kernel's crc32c(): no inversion at the start or the end. */
nxfs_u32_t nxfs_c_crc32c(nxfs_u32_t crc, const unsigned char *data,
			 nxfs_size_t len);
void *nxfs_c_enter_ctx(unsigned int changing);
void nxfs_c_leave_ctx(void *prev);
unsigned char *nxfs_c_alloc(nxfs_size_t size, nxfs_size_t align);
void nxfs_c_free(unsigned char *ptr, nxfs_size_t size, nxfs_size_t align);
/*
 * Calls f(data) and returns false; true if it ended in nxfs_c_panic(), which
 * comes back here and gives up the frames between. With too little stack left
 * f runs on a worker of the mount that @dev is.
 */
_Bool nxfs_c_try(void *dev, void (*f)(void *data), void *data);
/* Like nxfs_c_try(), but always runs on the caller's stack (no workqueue). */
_Bool nxfs_c_try_direct(void (*f)(void *data), void *data);
/* A panic of the core, at this place of its source. Does not come back. */
void nxfs_c_panic(const unsigned char *file, nxfs_size_t len, nxfs_u32_t line);

#ifdef __cplusplus
}
#endif

#endif

