// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

#include <linux/align.h>
#include <linux/anon_inodes.h>
#include <linux/atomic.h>
#include <linux/bio.h>
#include <linux/blkdev.h>
#include <linux/capability.h>
#include <linux/compat.h>
#include <linux/completion.h>
#include <linux/crc32.h>
#include <linux/ctype.h>
#include <linux/delayed_call.h>
#include <linux/err.h>
#include <linux/errseq.h>
#include <linux/exportfs.h>
#include <linux/fadvise.h>
#include <linux/falloc.h>
#include <linux/fiemap.h>
#include <linux/file.h>
#include <linux/fileattr.h>
#include <linux/kprobes.h>
#include <linux/fs.h>
#include <linux/fs_context.h>
#include <linux/fs_parser.h>
#include <linux/fs_struct.h>
#include <linux/hash.h>
#include <linux/highmem.h>
#include <linux/init.h>
#include <linux/iversion.h>
#include <linux/jiffies.h>
#include <linux/limits.h>
#include <linux/log2.h>
#include <linux/mm.h>
#include <linux/mnt_idmapping.h>
#include <linux/module.h>
#include <linux/mount.h>
#include <linux/pagemap.h>
#include <linux/posix_acl.h>
#include <linux/posix_acl_xattr.h>
#include <linux/rcupdate.h>
#include <linux/rmap.h>
#include <linux/rwsem.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/sched/task_stack.h>
#include <linux/security.h>
#include <linux/seq_file.h>
#include <linux/shrinker.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/statfs.h>
#include <linux/timekeeping.h>
#include <linux/uaccess.h>
#include <linux/workqueue.h>
#include <linux/writeback.h>
#include <linux/xattr.h>

#include "nxfs_ioctl.h"
#include "nxfs_kmod.h"
#include "nxfs_io.h"
#include "nxfs_space.h"

static_assert(sizeof(struct nxfs_k_attr) == 120);
static_assert(sizeof(struct nxfs_k_mount_opts) == 32);
static_assert(sizeof(struct nxfs_k_subvol) == 24);
static_assert(sizeof(struct nxfs_k_subvol_info) == 296);
static_assert(sizeof(struct nxfs_ioc_subvol) == 296);
static_assert(offsetof(struct nxfs_k_subvol_info, name) ==
	      offsetof(struct nxfs_ioc_subvol, name));
static_assert(sizeof(struct nxfs_k_setattr) == 72);
static_assert(sizeof(struct nxfs_k_run) == 32);
static_assert(sizeof(struct nxfs_k_piece) == 16);
static_assert(sizeof(struct nxfs_k_xattr) == 4 * sizeof(size_t));
static_assert(NXFS_K_FALLOC_KEEP_SIZE == FALLOC_FL_KEEP_SIZE);
static_assert(NXFS_K_FALLOC_PUNCH_HOLE == FALLOC_FL_PUNCH_HOLE);
static_assert(NXFS_K_FALLOC_ZERO_RANGE == FALLOC_FL_ZERO_RANGE);

#define NXFS_DEFAULT_COMMIT_SECS	5U
#define NXFS_MAX_COMMIT_SECS		3600U
#define NXFS_DEFAULT_MAX_DIRTY_NODES	2048U
#define NXFS_TRIM_MAX_MINLEN		((u64)SZ_1G)	/* the largest block group */
#define NXFS_MAX_INIT_XATTRS		16U
#define NXFS_RECLAIM_BUDGET		16ULL
#define NXFS_DISCARD_RANGES		8U	/* discards in one step */
/* Of these, the larger ones that come one after the other. */
#define NXFS_RECLAIM_ROOMY_STEPS	2ULL
/* The worker rests so many times as long as it took. */
#define NXFS_RECLAIM_PAUSE		4ULL
#define NXFS_UMOUNT_RECLAIM_BUDGET	64ULL
/* How often a task makes room while others keep it from being all there is. */
#define NXFS_ROOM_ROUNDS		20
#define NXFS_DIR_BUF_SIZE		8192

/*
 * Stack that a changing call of the core needs: core/stack-depth.py calculates
 * its deepest path (at most CHANGING there, 14 KiB), and the rest is for the
 * functions between the check and the core. Such a path is rare: the most that
 * tests have used is 11.4 KiB, with the block layer.
 */
#define NXFS_STACK_KIB(quarters) \
	((quarters) * 256 * (IS_ENABLED(CONFIG_KASAN) ? 2 : 1))
#define NXFS_CALL_STACK		NXFS_STACK_KIB(58)	/* 14.5 KiB */

/* The same for a reading call. */
#define NXFS_READ_STACK		NXFS_STACK_KIB(42)	/* 10.5 KiB */

/*
 * Stack for what the core calls: the block layer with a driver, and memory
 * reclaim, which nobody has bounded. With less, that goes to a worker, and the
 * core waits for it; this takes up to 1.9 KiB (HAND_OVER in stack-depth.py).
 */
#define NXFS_IO_STACK		NXFS_STACK_KIB(20)	/* 5 KiB */

/*
 * The largest folio of the page cache: 64 KiB. Larger ones gain little, and a
 * store through a mapping makes the whole folio dirty.
 */
#define NXFS_FOLIO_ORDER		4U
#define NXFS_FOLIO_PAGES		(1U << NXFS_FOLIO_ORDER)
#define NXFS_FOLIO_SIZE			((size_t)NXFS_FOLIO_PAGES * PAGE_SIZE)
#define NXFS_FALLOC_SUPPORTED \
	(FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE)

/* The most pages that one read-ahead request takes. */
#define NXFS_RA_PAGES			256U
/*
 * How far a sequential reader is read ahead, unless the administrator chose a
 * value. Each request must find its extents and checksums first: more than the
 * kernel's 128 KiB keeps the device busy meanwhile.
 */
#define NXFS_RA_WINDOW			(SZ_2M / PAGE_SIZE)
/* Clean tree nodes may take 1/64 of the memory, within these limits (MiB). */
#define NXFS_CACHE_MIN_MIB		4UL
#define NXFS_CACHE_MAX_MIB		128UL

/* Pages of one writeback run, and of the run a mount keeps for low memory. */
#define NXFS_WB_PAGES			256U
#define NXFS_WB_MIN_PAGES		16U
#define NXFS_WB_RESERVE_PAGES		32U

/*
 * Test-only write/flush fault injection (0 = off). When set to N > 0, the Nth
 * subsequent device write (or flush) returns -EIO so VM tests can exercise
 * lost_batch / forced-RO abort even without device-mapper in the initrd.
 * Only a build with NXFS_FAULTS=1 has the parameters (nxfs_io.h).
 */
static unsigned int nxfs_fail_write_after;
NXFS_FAULT_PARAM(fail_write_after, nxfs_fail_write_after, uint,
		 "Test hook: fail the Nth device write with -EIO (0 = off)");

static unsigned int nxfs_fail_flush_after;
NXFS_FAULT_PARAM(fail_flush_after, nxfs_fail_flush_after, uint,
		 "Test hook: fail the Nth device flush with -EIO (0 = off)");

static unsigned int nxfs_fail_charge;
NXFS_FAULT_PARAM(fail_charge, nxfs_fail_charge, uint,
		 "Test hook: 1 = no space for more dirty pages, 2 = page faults give up their locks to get it (0 = off)");

static bool nxfs_fail_large_alloc;
NXFS_FAULT_PARAM(fail_large_alloc, nxfs_fail_large_alloc, bool,
		 "Test hook: changing calls get no memory that may be refused");

static bool nxfs_no_stack;
NXFS_FAULT_PARAM(no_stack, nxfs_no_stack, bool,
		 "Test hook: act as if the stack of the caller were too short");

static bool nxfs_low_stack;
NXFS_FAULT_PARAM(low_stack, nxfs_low_stack, bool,
		 "Test hook: act as if the core had left too little stack for I/O and memory reclaim");

static unsigned int nxfs_panic_after;
NXFS_FAULT_PARAM(panic_after, nxfs_panic_after, uint,
		 "Test hook: the core panics at its Nth allocation (0 = off)");

static bool nxfs_panic_null;
NXFS_FAULT_PARAM(panic_null, nxfs_panic_null, bool,
		 "Test hook: panic_after gives no memory instead, and the core itself panics if it cannot do without");

static struct kmem_cache *nxfs_inode_cache;
/* Checks what read-ahead has read. */
static struct workqueue_struct *nxfs_read_wq;

/* nxfs_try.S */
unsigned long nxfs_try_call(void (*f)(void *data), void *data, void **stack);
void nxfs_try_escape(void *stack);

/*
 * Once loaded, the VFS inode is right about mode, owner, size and times; the
 * core learns sizes and times later (writepages, write_inode). i_blocks and
 * core_size only change under sbi->lock.
 */
struct nxfs_inode_info {
	struct inode vfs_inode;
	spinlock_t lock;	/* pinned_open, dirty_pages */
	bool pinned_open;
	bool blocks_shrinking;	/* the core still frees blocks past the end */
	bool flush_on_close;	/* emptied by a truncate: see nxfs_release */
	bool write_reserved;	/* under i_rwsem: see nxfs_write_reserved */
	u64 dirty_pages;	/* admitted pages the core has not written yet */
	loff_t core_size;	/* the size the core has */
	atomic_t lost_runs;	/* writeback runs that failed; see nxfs_flush_since */
	int lost_error;		/* of the last one */
	/*
	 * writepages holds it shared from the first page it takes to the end
	 * of the last core call; a size change holds it exclusively, so no
	 * write can bring back what a truncate just cut off.
	 */
	struct rw_semaphore wb_sem;
	u64 flags;
	struct timespec64 btime;
};

/* Pages on the way to the core, in ascending order. */
struct nxfs_wb_run {
	unsigned char *buf;
	unsigned int max;	/* pages */
	unsigned int nr;	/* folios that end with this run */
	unsigned int admitted;	/* pages of the run that hold a charge */
	unsigned int pages;	/* in the run, at most @max */
	unsigned int pieces;	/* pages that follow each other are one */
	size_t len;
	struct nxfs_k_piece *piece;	/* behind folio[], as many */
	struct folio *folio[] __counted_by(max);
};

struct nxfs_fs_context {
	unsigned int commit_secs;
	u8 atime_mode;		/* 0=relatime (default), 1=noatime, 2=strictatime */
	bool atime_set;
	bool nodiratime;
	bool discard;
	bool compress;
	bool sync_mount;
	bool norecovery;	/* what "ro" means here in any case */
	/* One of them at most; with neither the default subvolume. */
	char *subvol_name;
	u64 subvol_id;
	bool filled;		/* the superblock is a new one */
};

struct nxfs_sb_info {
#ifdef NXFS_STACK_USE
	unsigned long *painted;		/* under @lock */
#endif
	struct super_block *sb;
	struct nxfs_k *core;
	struct mutex lock;
	struct nxfs_io io;	/* under @lock */
	/* Saved PF_MEMALLOC_NOFS state while holding @lock. */
	unsigned int nofs_flags;
	/* True while the engine is mounted/remounting read-write. */
	bool writable;
	bool discard;
	bool compress;
	bool sync_mount;
	bool nodiratime;
	/* As it was asked for, for show_options: NULL and 0 is the default one. */
	char *subvol_name;
	u64 subvol_id;
	u64 subvol;		/* the number of the one that is mounted */
	u8 atime_mode;
	unsigned int commit_secs;

	/*
	 * Counts the changing calls (under @lock): attributes read from the
	 * core are current while it has not moved.
	 */
	u64 change_seq;
	/* The highest number of an inode that was looked up (under @lock). */
	u64 highest_ino;

	/* Space promised to dirty pages and calls (WRITE_DESIGN.md, section 5). */
	struct nxfs_space space;
	/*
	 * A commit did not make room for times (under @lock): none for them
	 * again until there is some.
	 */
	bool times_short;

	/* Writeback goes on with this run when memory is short. */
	struct mutex wb_reserve_lock;
	/* One snapshot at a time: each one freezes the volume. */
	struct mutex snapshot_lock;
	struct nxfs_wb_run *wb_reserve;

	/* Single-threaded worker for changing calls & periodic commit/reclaim. */
	struct workqueue_struct *wq;
	struct delayed_work commit_work;
	struct delayed_work discard_work;	/* with the option "discard" */
	struct work_struct gone_work;
	/*
	 * For tasks with little stack left: reading calls, and what the core
	 * asks for (I/O and allocations). For each mount: a mount on a loop
	 * device can wait for the mount that has its file, and must not take
	 * the rescuer from it.
	 */
	struct workqueue_struct *call_wq;
	struct workqueue_struct *stack_wq;

	/* Shrinker for clean tree nodes in the core cache. */
	struct shrinker *shrinker;
	unsigned long cache_nodes;	/* updated under @lock */

	/* Failure / freeze state. */
	atomic_t aborted;
	bool gone;		/* the device: reads fail, too */
	atomic_t frozen;
};

struct nxfs_dir_ent_hdr {
	u64 ino;
	u64 next;
	u16 name_len;
	u8 type;
	u8 pad;
};

struct nxfs_dir_batch {
	unsigned char *buf;
	size_t cap;
	size_t used;
	int error;
};

static const struct super_operations nxfs_super_ops;
static const struct inode_operations nxfs_dir_iops;
static const struct inode_operations nxfs_file_iops;
static const struct inode_operations nxfs_symlink_iops;
static const struct inode_operations nxfs_special_iops;
static const struct file_operations nxfs_file_fops;
static const struct file_operations nxfs_dir_fops;
static const struct address_space_operations nxfs_aops;

/*
 * Times of changes come from ktime_get_coarse_real_ts64(), the clock of
 * current_time(): with a finer one, a file could be written "before" it was
 * created.
 */

static inline struct nxfs_sb_info *nxfs_sbi(struct super_block *sb)
{
	return sb->s_fs_info;
}

static inline struct nxfs_inode_info *nxfs_i(struct inode *inode)
{
	return container_of(inode, struct nxfs_inode_info, vfs_inode);
}

#ifdef NXFS_STACK_USE
/*
 * Test builds (make ccflags-y+=-DNXFS_STACK_USE): how much stack is used while
 * sbi->lock is held, by the core and by all that it calls. The free part of
 * the stack is painted at the lock, and what has changed is seen at the unlock.
 * Each new record of a place that takes the lock goes to the log.
 */
#define NXFS_PAINT	0x6e7866735f737461UL

static struct {
	unsigned long ip, used;
} nxfs_most_used[64];
static unsigned long nxfs_least_left = THREAD_SIZE;

/* How often a call, I/O or an allocation went to a worker for lack of stack. */
static atomic_t nxfs_moved_calls, nxfs_moved_io, nxfs_moved_allocs;
#define nxfs_count_moved(what)	atomic_inc(&nxfs_moved_##what)

static void nxfs_tell_moved(void)
{
	pr_info("nxfs stack: moved %d calls, %d I/O, %d allocations\n",
		atomic_read(&nxfs_moved_calls), atomic_read(&nxfs_moved_io),
		atomic_read(&nxfs_moved_allocs));
}

static unsigned long *nxfs_stack_low(void)
{
	/* Not the STACK_END_MAGIC. */
	return (unsigned long *)task_stack_page(current) + 8;
}

static noinline void nxfs_stack_paint(struct nxfs_sb_info *sbi)
{
	unsigned long *p = (unsigned long *)(current_stack_pointer & ~7UL) - 16;

	sbi->painted = p;
	for (; p >= nxfs_stack_low(); p--)
		WRITE_ONCE(*p, NXFS_PAINT);
}

/* The same for what a hand-over to a worker takes below the caller. */
static unsigned long nxfs_most_below;

static __always_inline unsigned long *nxfs_paint_below(void)
{
	unsigned long *top = (unsigned long *)(current_stack_pointer & ~7UL) - 1;
	unsigned long *p;

	for (p = top; p >= nxfs_stack_low(); p--)
		WRITE_ONCE(*p, NXFS_PAINT);
	return top;
}

static __always_inline void nxfs_look_below(unsigned long *top)
{
	unsigned long *p = nxfs_stack_low();
	unsigned long used;

	while (p < top && READ_ONCE(*p) == NXFS_PAINT)
		p++;
	used = (top - p) * sizeof(*p);
	if (used > READ_ONCE(nxfs_most_below)) {
		WRITE_ONCE(nxfs_most_below, used);
		pr_info("nxfs stack: a hand-over took %lu\n", used);
	}
}

static noinline void nxfs_stack_look(struct nxfs_sb_info *sbi,
				     unsigned long ip)
{
	unsigned long *low = nxfs_stack_low(), *p = low;
	unsigned long used, left;
	int i = 0;

	while (p < sbi->painted && READ_ONCE(*p) == NXFS_PAINT)
		p++;
	used = (sbi->painted - p) * sizeof(*p);
	left = (p - low) * sizeof(*p);
	while (i < ARRAY_SIZE(nxfs_most_used) - 1 && nxfs_most_used[i].ip &&
	       nxfs_most_used[i].ip != ip)
		i++;
	if (used > nxfs_most_used[i].used || left < nxfs_least_left) {
		nxfs_most_used[i].ip = ip;
		nxfs_most_used[i].used = max(nxfs_most_used[i].used, used);
		nxfs_least_left = min(nxfs_least_left, left);
		pr_info("nxfs stack: %lu used, %lu left in %pS (%s); least %lu\n",
			used, left, (void *)ip,
			current->flags & PF_WQ_WORKER ? "worker" : "caller",
			nxfs_least_left);
	}
}
#else
static inline void nxfs_stack_paint(struct nxfs_sb_info *sbi) { }
static inline void nxfs_stack_look(struct nxfs_sb_info *sbi,
				   unsigned long ip) { }
static inline void nxfs_tell_moved(void) { }
static inline unsigned long *nxfs_paint_below(void) { return NULL; }
static inline void nxfs_look_below(unsigned long *top) { }
#define nxfs_count_moved(what)	do { } while (0)
#endif

/* A program gets only an error for a bad block: say which one it was. */
static void nxfs_tell_faults(struct nxfs_sb_info *sbi)
{
	struct nxfs_k_fault f;

	while (nxfs_k_take_fault(sbi->core, &f)) {
		const char *how = f.error == -EIO ? "cannot be read" : "is damaged";

		if (f.tree)
			pr_err_ratelimited("nxfs (%s): block %llu, a node of tree %llu, %s\n",
					   sbi->sb->s_id, f.block, f.tree, how);
		else
			pr_err_ratelimited("nxfs (%s): block %llu, data of a file, %s\n",
					   sbi->sb->s_id, f.block, how);
	}
}

/*
 * Every Rust core call runs under PF_MEMALLOC_NOFS so slab/vmalloc/bio/buffer
 * allocations made while holding sbi->lock (or inside reclaim-reachable
 * read_folio/readahead paths) never recurse into filesystem reclaim.
 */
static inline void nxfs_lock(struct nxfs_sb_info *sbi)
{
	mutex_lock(&sbi->lock);
	sbi->nofs_flags = memalloc_nofs_save();
	nxfs_stack_paint(sbi);
}

static void nxfs_abort_sb(struct nxfs_sb_info *sbi, int err, const char *where);

static inline void nxfs_unlock(struct nxfs_sb_info *sbi)
{
	unsigned int nofs_flags = sbi->nofs_flags;

	if (sbi->core) {
		nxfs_tell_faults(sbi);
		/* Also after a reading call, which only a panic can do. */
		if (unlikely(nxfs_k_is_dead(sbi->core))) {
			nxfs_io_drop(&sbi->io);
			nxfs_abort_sb(sbi, -EIO, "a call that has panicked");
			WRITE_ONCE(sbi->cache_nodes, 0);
		} else {
			WRITE_ONCE(sbi->cache_nodes,
				   nxfs_k_cache_nodes(sbi->core));
		}
	} else {
		WRITE_ONCE(sbi->cache_nodes, 0);
	}
	nxfs_stack_look(sbi, _THIS_IP_);
	memalloc_nofs_restore(nofs_flags);
	mutex_unlock(&sbi->lock);
}

/* No change is accepted from here on. No @where: somebody has asked for it. */
static void nxfs_abort_sb(struct nxfs_sb_info *sbi, int err, const char *where)
{
	if (atomic_cmpxchg(&sbi->aborted, 0, 1) == 0) {
		if (where)
			pr_crit("nxfs (%s): changes could not be written (error %d in %s): read-only until it is mounted again. 'nxfs fsck' tells whether the volume is damaged\n",
				sbi->sb->s_id, err, where);
		else
			pr_notice("nxfs (%s): shut down on request: read-only until it is mounted again\n",
				  sbi->sb->s_id);
		WRITE_ONCE(sbi->writable, false);
		/* The log has the reason; for programs, their data is lost. */
		errseq_set(&sbi->sb->s_wb_err, -EIO);
		/*
		 * For user space. Without s_umount a remount can undo it: what
		 * counts is @aborted. Not while it is frozen: thaw_super() would
		 * take it for a mount that was read-only when it was frozen, and
		 * not let the writers go on. nxfs_unfreeze_fs() does it then.
		 */
		if (!atomic_read(&sbi->frozen))
			sbi->sb->s_flags |= SB_RDONLY;
	}
}

/* No change can become durable any more, and every sync has to say so. */
static bool nxfs_is_over(struct nxfs_sb_info *sbi)
{
	return atomic_read(&sbi->aborted) || READ_ONCE(sbi->gone);
}

static int nxfs_check_writable(struct super_block *sb)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);

	if (nxfs_is_over(sbi))
		return -EIO;
	/*
	 * s_readonly_remount: a forced remount (sysrq-u) does not wait for
	 * mappings and open files. No page may get dirty behind its sync.
	 */
	if (sb_rdonly(sb) || !READ_ONCE(sbi->writable) ||
	    READ_ONCE(sb->s_readonly_remount))
		return -EROFS;
	return 0;
}

/*
 * After a changing call (under sbi->lock): take over what the core has left,
 * for @pages dirty pages and @calls reservations that it now accounts for.
 */
static void nxfs_note_change(struct nxfs_sb_info *sbi, u64 pages, u64 calls)
{
	sbi->change_seq++;
	nxfs_space_settle(&sbi->space, sbi->core ? nxfs_k_room(sbi->core) : 0,
			  pages, calls);
}

static void nxfs_arm_commit_work(struct nxfs_sb_info *sbi, unsigned long delay)
{
	if (!sbi->wq || !READ_ONCE(sbi->writable) ||
	    atomic_read(&sbi->aborted) || atomic_read(&sbi->frozen))
		return;
	queue_delayed_work(sbi->wq, &sbi->commit_work, delay);
}

static void nxfs_arm_after_mutation(struct nxfs_sb_info *sbi)
{
	if (sbi->sync_mount || (sbi->sb->s_flags & SB_SYNCHRONOUS))
		return;
	nxfs_arm_commit_work(sbi, sbi->commit_secs * HZ);
	/* Not only after commit_work: calls commit, too. */
	if (READ_ONCE(sbi->discard) && sbi->wq)
		queue_delayed_work(sbi->wq, &sbi->discard_work, HZ);
}

/*
 * A changing core call runs in the caller's context if its stack has room for
 * it, else on a worker of sbi->wq, with a fresh stack; sbi->lock lets one run
 * at a time in either case. A task in memory reclaim (PF_MEMALLOC) always
 * takes the worker: its allocations would use up the emergency reserves.
 *
 * current->journal_info is set for the task that runs the core by
 * nxfs_c_enter_ctx(). The caller waits uninterruptibly because it may hold
 * parent/child i_rwsem (or s_umount) and owns the request struct on its stack
 * until complete().
 */
typedef int (*nxfs_worker_fn)(struct nxfs_sb_info *sbi, void *arg);

struct nxfs_work_req {
	struct work_struct work;
	struct completion done;
	unsigned int flags;
	struct nxfs_sb_info *sbi;
	nxfs_worker_fn fn;
	void *arg;
	u64 pages;	/* charged pages that @fn writes (or gives up) */
	u64 calls;	/* reservations that @fn uses */
	int ret;
};

static int nxfs_run_here(struct nxfs_sb_info *sbi, nxfs_worker_fn fn,
			 void *arg, u64 pages, u64 calls)
{
	int ret;

	nxfs_lock(sbi);
	ret = fn(sbi, arg);
	if (ret && sbi->core && nxfs_k_is_aborted(sbi->core) == 1)
		nxfs_abort_sb(sbi, ret, "core");
	nxfs_note_change(sbi, pages, calls);
	nxfs_unlock(sbi);
	return ret;
}

/* What a worker must not do for the caller either: a loop device sets NOIO. */
static unsigned int nxfs_task_limits(void)
{
	return current->flags & (PF_MEMALLOC_NOFS | PF_MEMALLOC_NOIO);
}

static void nxfs_worker_trampoline(struct work_struct *work)
{
	struct nxfs_work_req *req =
		container_of(work, struct nxfs_work_req, work);
	unsigned int flags;

	flags = memalloc_flags_save(req->flags);
	req->ret = nxfs_run_here(req->sbi, req->fn, req->arg, req->pages,
				 req->calls);
	memalloc_flags_restore(flags);
	complete(&req->done);
}

/* 0 on another stack than the task's own. */
static unsigned long nxfs_stack_left(void)
{
	unsigned long low = (unsigned long)task_stack_page(current);
	unsigned long sp = current_stack_pointer;

	if (unlikely(READ_ONCE(nxfs_no_stack)) &&
	    !(current->flags & PF_WQ_WORKER))
		return 0;
	return sp > low && sp - low < THREAD_SIZE ? sp - low : 0;
}

static bool nxfs_stack_has_room(void)
{
	return nxfs_stack_left() >= NXFS_CALL_STACK;
}

static int nxfs_run_on_worker(struct nxfs_sb_info *sbi, nxfs_worker_fn fn,
			      void *arg, u64 pages, u64 calls)
{
	struct nxfs_work_req req;

	INIT_WORK_ONSTACK(&req.work, nxfs_worker_trampoline);
	init_completion(&req.done);
	req.sbi = sbi;
	req.fn = fn;
	req.arg = arg;
	req.pages = pages;
	req.calls = calls;
	req.flags = nxfs_task_limits();
	req.ret = 0;

	queue_work(sbi->wq, &req.work);
	wait_for_completion(&req.done);
	destroy_work_on_stack(&req.work);
	return req.ret;
}

static int nxfs_run_work(struct nxfs_sb_info *sbi, nxfs_worker_fn fn,
			 void *arg, u64 pages, u64 calls)
{
	if (!(current->flags & PF_MEMALLOC) && nxfs_stack_has_room())
		return nxfs_run_here(sbi, fn, arg, pages, calls);
	nxfs_count_moved(calls);
	return nxfs_run_on_worker(sbi, fn, arg, pages, calls);
}

static int nxfs_run_changing(struct nxfs_sb_info *sbi, nxfs_worker_fn fn,
			     void *arg)
{
	return nxfs_run_work(sbi, fn, arg, 0, 0);
}

/*
 * One step of reclaim, on the worker after a commit. Not if it could take the
 * space of dirty pages: @more is set, and the caller writes them back first.
 */
static int nxfs_reclaim_step(struct nxfs_sb_info *sbi, u64 budget,
			     const struct timespec64 *ts, int *more)
{
	u64 calls, big = 0;
	bool roomy, fits;
	int ret = 0;

	/* What the commit has left; no page can take the space from here on. */
	nxfs_note_change(sbi, 0, 0);
	*more = 1;
	/* One transaction at a time: each has its space set aside. */
	for (; budget && *more && !ret && big < NXFS_RECLAIM_ROOMY_STEPS;
	     budget--) {
		calls = NXFS_RECLAIM_CALLS_ROOMY;
		roomy = nxfs_space_try_calls(&sbi->space, calls);
		if (roomy) {
			big++;
		} else {
			calls = NXFS_RECLAIM_CALLS;
			nxfs_space_add_calls(&sbi->space, calls);
		}
		fits = roomy || nxfs_space_call_fits(&sbi->space);
		if (fits)
			ret = nxfs_k_reclaim_step(sbi->core, 1, roomy,
						  ts->tv_sec, ts->tv_nsec,
						  more);
		nxfs_note_change(sbi, 0, calls);
		if (!fits)
			break;
	}
	return ret;
}

struct nxfs_make_room_args {
	struct timespec64 ts;
	int more;
};

static int nxfs_do_make_room(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_make_room_args *a = opaque;
	int ret;

	ret = nxfs_k_commit_batch(sbi->core, a->ts.tv_sec, a->ts.tv_nsec);
	if (ret)
		return ret;
	return nxfs_reclaim_step(sbi, NXFS_RECLAIM_BUDGET, &a->ts, &a->more);
}

static void nxfs_flush_inode(struct inode *inode)
{
	/* Errors stay recorded in the mapping for the next fsync. */
	filemap_fdatawrite(inode->i_mapping);
	filemap_fdatawait_keep_errors(inode->i_mapping);
}

/* Write back all dirty pages. Locks as for nxfs_make_room(). */
static void nxfs_flush_all(struct super_block *sb)
{
	struct inode *inode, *last = NULL;

	if (down_read_trylock(&sb->s_umount)) {
		sync_inodes_sb(sb);
		up_read(&sb->s_umount);
		return;
	}
	/*
	 * Somebody holds s_umount and may be waiting for us: a freeze does,
	 * for all page faults. No other call writes the pages of a super block
	 * without it, but its files can be flushed one by one. (The walk is
	 * that of drop_pagecache_sb().)
	 */
	spin_lock(&sb->s_inode_list_lock);
	list_for_each_entry(inode, &sb->s_inodes, i_sb_list) {
		if (!mapping_tagged(inode->i_mapping, PAGECACHE_TAG_DIRTY) &&
		    !mapping_tagged(inode->i_mapping, PAGECACHE_TAG_WRITEBACK))
			continue;
		if (!igrab(inode))
			continue;
		spin_unlock(&sb->s_inode_list_lock);
		iput(last);
		last = inode;
		nxfs_flush_inode(inode);
		cond_resched();
		spin_lock(&sb->s_inode_list_lock);
	}
	spin_unlock(&sb->s_inode_list_lock);
	iput(last);
}

/*
 * Space is short: write dirty pages back, so that they take what they need
 * instead of their charge, commit, and reclaim deleted files until @extra more
 * blocks fit. @inode's pages first; with @all also those of every other file.
 * True if this was all: no page is left to write, no file to reclaim.
 *
 * The caller may hold i_rwsem locks, but no folio lock, invalidate_lock or
 * wb_sem: this waits for writepages of any inode. It is inside
 * sb_start_write() or sb_start_pagefault(), and a freeze that waits for it
 * holds s_umount: hence only a trylock.
 */
static bool nxfs_make_room(struct nxfs_sb_info *sbi, struct inode *inode,
			   bool all, u64 extra)
{
	struct nxfs_make_room_args args;
	bool waits;
	int ret;

	if (inode)
		nxfs_flush_inode(inode);
	if (all)
		nxfs_flush_all(sbi->sb);
	/* The first files to go may free nothing: a snapshot can hold them. */
	do {
		args.more = 0;
		ktime_get_coarse_real_ts64(&args.ts);
		ret = nxfs_run_changing(sbi, nxfs_do_make_room, &args);
		/* Reclaim may not have run: first the pages must go. */
		waits = args.more && nxfs_space_pages(&sbi->space);
	} while (!ret && args.more && !waits && !fatal_signal_pending(current) &&
		 nxfs_space_short(&sbi->space, extra));
	/* An error: not even reclaim finds the space that it needs. */
	if (!nxfs_space_pages(&sbi->space))
		return ret || !args.more;
	/*
	 * Pages of other tasks: being written, or not even dirty, between
	 * their charge and the copy of the data. That takes a moment.
	 */
	if (all)
		schedule_timeout_uninterruptible(1);
	return false;
}

/*
 * Before a call that uses space: reserve it, and wait until the pages that
 * were already accepted have theirs too. The reservation comes first, or other
 * writers could take what the flush gives back. Locks as for nxfs_make_room().
 * nxfs_run_reserved() takes the reservation over.
 *
 * Once there are no dirty pages, the core alone decides whether the call fits.
 * If some stay all the time, a call that @frees goes on: a full volume must let
 * files go, and the core has a reserve for it. Any other gets -ENOSPC.
 */
static int nxfs_reserve_calls(struct nxfs_sb_info *sbi, u64 calls, bool frees)
{
	int round, ret;

	nxfs_space_add_calls(&sbi->space, calls);
	for (round = 0;; round++) {
		ret = nxfs_check_writable(sbi->sb);
		if (ret || nxfs_space_call_fits(&sbi->space))
			break;
		if (fatal_signal_pending(current)) {
			ret = -EINTR;
			break;
		}
		if (round == NXFS_ROOM_ROUNDS) {
			ret = frees ? 0 : -ENOSPC;
			break;
		}
		nxfs_make_room(sbi, NULL, true, 0);
	}
	if (ret)
		nxfs_space_drop_calls(&sbi->space, calls);
	return ret;
}

static int nxfs_reserve_call(struct nxfs_sb_info *sbi, bool frees)
{
	return nxfs_reserve_calls(sbi, 1, frees);
}

static int nxfs_run_reserved(struct nxfs_sb_info *sbi, nxfs_worker_fn fn,
			     void *arg)
{
	return nxfs_run_work(sbi, fn, arg, 0, 1);
}

/*
 * A changing call that uses space, and @frees some in the end or does not. It
 * fails with -ENOSPC only when nothing can be written back or reclaimed. Locks
 * as for nxfs_make_room().
 */
static int nxfs_run_using_space(struct nxfs_sb_info *sbi, nxfs_worker_fn fn,
				void *arg, bool frees)
{
	int ret;

	ret = nxfs_reserve_call(sbi, frees);
	if (ret)
		return ret;
	ret = nxfs_run_reserved(sbi, fn, arg);
	if (ret != -ENOSPC)
		return ret;
	nxfs_make_room(sbi, NULL, true, NXFS_CALL_CHARGE);
	ret = nxfs_reserve_call(sbi, frees);
	return ret ? ret : nxfs_run_reserved(sbi, fn, arg);
}

static void nxfs_uncharge_pages(struct inode *inode, unsigned int n)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);

	if (!n)
		return;
	nxfs_space_drop_pages(&nxfs_sbi(inode->i_sb)->space, n);
	spin_lock(&ni->lock);
	ni->dirty_pages -= n;
	spin_unlock(&ni->lock);
}

/* Promise the space for @n more dirty pages of @inode, if it is there. */
static bool nxfs_try_charge_pages(struct inode *inode, unsigned int n)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);

	if (unlikely(READ_ONCE(nxfs_fail_charge) & 1))
		return false;
	if (!nxfs_space_add_pages(&nxfs_sbi(inode->i_sb)->space, n))
		return false;
	spin_lock(&ni->lock);
	ni->dirty_pages += n;
	spin_unlock(&ni->lock);
	return true;
}

/*
 * The same, making room if there is none, or fail with -ENOSPC: a write that
 * succeeded does not run out of space later. Locks as for nxfs_make_room().
 */
static int nxfs_charge_pages(struct inode *inode, unsigned int n)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	bool was_all = false;
	int round, ret;

	for (round = 0;; round++) {
		ret = nxfs_check_writable(inode->i_sb);
		if (ret)
			return ret;
		if (nxfs_try_charge_pages(inode, n))
			return 0;
		if (fatal_signal_pending(current))
			return -EINTR;
		if (was_all || round == NXFS_ROOM_ROUNDS)
			return -ENOSPC;
		/* The pages of this file first, then all. */
		was_all = nxfs_make_room(sbi, inode, round > 0,
					 n * NXFS_PAGE_CHARGE);
	}
}

/* Count @n more dirty pages of @inode, whether there is space or not. */
static int nxfs_force_charge_pages(struct inode *inode, unsigned int n)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);
	int ret = nxfs_check_writable(inode->i_sb);

	if (ret)
		return ret;
	nxfs_space_force_pages(&nxfs_sbi(inode->i_sb)->space, n);
	spin_lock(&ni->lock);
	ni->dirty_pages += n;
	spin_unlock(&ni->lock);
	return 0;
}

/*
 * A call of the core that is running. current->journal_info points to it, so
 * each task has its own, and what another file system has there is put back.
 */
struct nxfs_core_call {
	void *stack;		/* for nxfs_try_escape() */
	void *prev;		/* journal_info of the caller */
	bool changing;		/* it may write, and small allocations wait */
	struct nxfs_sb_info *sbi;	/* NULL: always on this stack */
};

static struct nxfs_core_call *nxfs_core_call(void)
{
	return current->journal_info;
}

/* Only called by the core, so inside nxfs_try_here(). */
void *nxfs_c_enter_ctx(unsigned int changing)
{
	struct nxfs_core_call *call = nxfs_core_call();
	bool prev = call->changing;

	call->changing = changing;
	return (void *)(unsigned long)prev;
}

void nxfs_c_leave_ctx(void *prev)
{
	nxfs_core_call()->changing = prev != NULL;
}

static bool nxfs_try_here(struct nxfs_sb_info *sbi, void (*f)(void *data),
			  void *data)
{
	struct nxfs_core_call call = {
		.prev = current->journal_info,
		.sbi = sbi,
	};
	unsigned long panicked;

	current->journal_info = &call;
	panicked = nxfs_try_call(f, data, &call.stack);
	current->journal_info = call.prev;
	return panicked;
}

struct nxfs_try_work {
	struct work_struct work;
	struct completion done;
	struct nxfs_sb_info *sbi;
	void (*f)(void *data);
	void *data;
	unsigned int flags;
	bool panicked;
};

static void nxfs_try_work_fn(struct work_struct *work)
{
	struct nxfs_try_work *w = container_of(work, struct nxfs_try_work,
					       work);
	unsigned int flags = memalloc_flags_save(w->flags);

	w->panicked = nxfs_try_here(w->sbi, w->f, w->data);
	memalloc_flags_restore(flags);
	complete(&w->done);
}

/*
 * Every call of the core comes through here. Changing calls have looked for
 * their stack before (nxfs_run_work); this is for the reading ones, which can
 * come from a page fault deep inside something else.
 */
bool nxfs_c_try(void *dev, void (*f)(void *data), void *data)
{
	struct nxfs_sb_info *sbi = dev;
	struct nxfs_try_work w = { .sbi = sbi, .f = f, .data = data };

	if (likely(nxfs_stack_left() >= NXFS_READ_STACK) || WARN_ON_ONCE(!sbi))
		return nxfs_try_here(sbi, f, data);

	nxfs_count_moved(calls);
	INIT_WORK_ONSTACK(&w.work, nxfs_try_work_fn);
	init_completion(&w.done);
	w.flags = nxfs_task_limits() | PF_MEMALLOC_NOFS;
	queue_work(sbi->call_wq, &w.work);
	wait_for_completion(&w.done);
	destroy_work_on_stack(&w.work);
	return w.panicked;
}

/*
 * Runs f(data) on the caller's stack without queuing to a workqueue: used
 * by shrinker and cache-count calls, which allocate nothing and do no I/O.
 */
bool nxfs_c_try_direct(void (*f)(void *data), void *data)
{
	return nxfs_try_here(NULL, f, data);
}

static blk_opf_t nxfs_write_opf(unsigned int flags)
{
	blk_opf_t opf = REQ_OP_WRITE | REQ_SYNC;

	if (flags & NXFS_C_WRITE_META)
		opf |= REQ_META;
	return opf;
}

static bool nxfs_maybe_fail(unsigned int *counter)
{
	unsigned int v = READ_ONCE(*counter);

	if (!v)
		return false;
	if (v > 1) {
		WRITE_ONCE(*counter, v - 1);
		return false;
	}
	return true;
}

/* Has the core left too little stack for the block layer or for reclaim? */
static bool nxfs_stack_is_low(void)
{
	return unlikely(nxfs_stack_left() < NXFS_IO_STACK ||
			READ_ONCE(nxfs_low_stack));
}

enum nxfs_io_op {
	NXFS_IO_READ_NODE,
	NXFS_IO_READ,
	NXFS_IO_WRITE,
	NXFS_IO_FLUSH,
	NXFS_IO_DISCARD,
};

struct nxfs_io_call {
	struct work_struct work;
	struct completion done;
	struct nxfs_io *io;
	enum nxfs_io_op op;
	u64 start;
	u64 count;
	unsigned char *buf;
	blk_opf_t opf;
	unsigned int flags;
	int ret;
};

static int nxfs_io_here(struct nxfs_io *io, enum nxfs_io_op op, u64 start,
			u64 count, unsigned char *buf, blk_opf_t opf)
{
	switch (op) {
	case NXFS_IO_READ_NODE:
		return nxfs_io_read_node(io, start, buf);
	case NXFS_IO_READ:
		return nxfs_io_read(io, start, count, buf);
	case NXFS_IO_WRITE:
		return nxfs_io_write(io, start, count, buf, opf);
	case NXFS_IO_FLUSH:
		return nxfs_io_flush(io);
	case NXFS_IO_DISCARD:
		return nxfs_io_discard(io, start, count);
	}
	return -EINVAL;
}

static void nxfs_io_call_fn(struct work_struct *work)
{
	struct nxfs_io_call *c = container_of(work, struct nxfs_io_call, work);
	unsigned int flags = memalloc_flags_save(c->flags);

	c->ret = nxfs_io_here(c->io, c->op, c->start, c->count, c->buf, c->opf);
	memalloc_flags_restore(flags);
	complete(&c->done);
}

/* The caller holds sbi->lock for the worker, so there is one such call. */
static noinline int nxfs_io_hand_over(struct nxfs_sb_info *sbi,
				      enum nxfs_io_op op, u64 start, u64 count,
				      unsigned char *buf, blk_opf_t opf)
{
	struct nxfs_io_call c = {
		.io = &sbi->io,
		.op = op,
		.start = start,
		.count = count,
		.buf = buf,
		.opf = opf,
		.flags = nxfs_task_limits() | PF_MEMALLOC_NOFS,
	};
	unsigned long *low = nxfs_paint_below();

	nxfs_count_moved(io);
	INIT_WORK_ONSTACK(&c.work, nxfs_io_call_fn);
	init_completion(&c.done);
	queue_work(sbi->stack_wq, &c.work);
	wait_for_completion(&c.done);
	nxfs_look_below(low);
	destroy_work_on_stack(&c.work);
	return c.ret;
}

static int nxfs_do_io(struct nxfs_sb_info *sbi, enum nxfs_io_op op, u64 start,
		      u64 count, unsigned char *buf, blk_opf_t opf)
{
	if (nxfs_stack_is_low())
		return nxfs_io_hand_over(sbi, op, start, count, buf, opf);
	return nxfs_io_here(&sbi->io, op, start, count, buf, opf);
}

int nxfs_c_read_block(void *dev, u64 block, unsigned char *buf)
{
	struct nxfs_sb_info *sbi = dev;

	return nxfs_do_io(sbi, NXFS_IO_READ_NODE, block, 1, buf, 0);
}

void nxfs_c_read_early(void *dev, u64 block)
{
	struct nxfs_sb_info *sbi = dev;

	if (!nxfs_stack_is_low())
		nxfs_io_read_early(&sbi->io, block);
}

int nxfs_c_read_blocks(void *dev, u64 start, size_t count,
			unsigned char *buf)
{
	struct nxfs_sb_info *sbi = dev;

	return nxfs_do_io(sbi, NXFS_IO_READ, start, count, buf, 0);
}

int nxfs_c_write_block(void *dev, u64 block, const unsigned char *buf,
		       unsigned int flags)
{
	struct nxfs_sb_info *sbi = dev;

	if (!sbi->writable || atomic_read(&sbi->aborted))
		return -EROFS;
	if (WARN_ON_ONCE(!nxfs_core_call()->changing))
		return -EINVAL;
	if (flags & ~NXFS_C_WRITE_META)
		return -EINVAL;
	if (unlikely(nxfs_maybe_fail(&nxfs_fail_write_after)))
		return -EIO;
	return nxfs_do_io(sbi, NXFS_IO_WRITE, block, 1, (unsigned char *)buf,
			  nxfs_write_opf(flags));
}

int nxfs_c_write_blocks(void *dev, u64 start, size_t count,
			const unsigned char *buf, unsigned int flags)
{
	struct nxfs_sb_info *sbi = dev;

	if (!sbi->writable || atomic_read(&sbi->aborted))
		return -EROFS;
	if (WARN_ON_ONCE(!nxfs_core_call()->changing))
		return -EINVAL;
	if (flags & ~NXFS_C_WRITE_META)
		return -EINVAL;
	if (unlikely(nxfs_maybe_fail(&nxfs_fail_write_after)))
		return -EIO;
	return nxfs_do_io(sbi, NXFS_IO_WRITE, start, count,
			  (unsigned char *)buf, nxfs_write_opf(flags));
}

int nxfs_c_flush(void *dev)
{
	struct nxfs_sb_info *sbi = dev;

	if (!sbi->writable || atomic_read(&sbi->aborted))
		return -EROFS;
	if (WARN_ON_ONCE(!nxfs_core_call()->changing))
		return -EINVAL;
	if (unlikely(nxfs_maybe_fail(&nxfs_fail_flush_after)))
		return -EIO;
	return nxfs_do_io(sbi, NXFS_IO_FLUSH, 0, 0, NULL, 0);
}

int nxfs_c_discard(void *dev, u64 start, u64 count)
{
	struct nxfs_sb_info *sbi = dev;

	if (!sbi->writable || atomic_read(&sbi->aborted))
		return -EROFS;
	if (WARN_ON_ONCE(!nxfs_core_call()->changing))
		return -EINVAL;
	if (!count || !bdev_max_discard_sectors(sbi->sb->s_bdev))
		return 0;
	return nxfs_do_io(sbi, NXFS_IO_DISCARD, start, count, NULL, 0);
}

u32 nxfs_c_crc32c(u32 crc, const unsigned char *data, size_t len)
{
	return crc32c(crc, data, len);
}

static void *nxfs_alloc_here(size_t size, gfp_t gfp)
{
	unsigned int nofs;
	void *p;

	if (size <= PAGE_SIZE)
		return kmalloc(size, gfp);
	nofs = memalloc_nofs_save();
	p = kvmalloc(size, gfp);
	memalloc_nofs_restore(nofs);
	return p;
}

struct nxfs_alloc_call {
	struct work_struct work;
	struct completion done;
	size_t size;
	gfp_t gfp;
	unsigned int flags;
	void *p;
};

static void nxfs_alloc_call_fn(struct work_struct *work)
{
	struct nxfs_alloc_call *c = container_of(work, struct nxfs_alloc_call,
						 work);
	unsigned int flags = memalloc_flags_save(c->flags);

	c->p = nxfs_alloc_here(c->size, c->gfp);
	memalloc_flags_restore(flags);
	complete(&c->done);
}

static noinline void *nxfs_alloc_hand_over(struct nxfs_sb_info *sbi,
					   size_t size, gfp_t gfp)
{
	struct nxfs_alloc_call c = {
		.size = size,
		.gfp = gfp,
		.flags = nxfs_task_limits(),
	};
	unsigned long *low = nxfs_paint_below();

	nxfs_count_moved(allocs);
	INIT_WORK_ONSTACK(&c.work, nxfs_alloc_call_fn);
	init_completion(&c.done);
	queue_work(sbi->stack_wq, &c.work);
	wait_for_completion(&c.done);
	nxfs_look_below(low);
	destroy_work_on_stack(&c.work);
	return c.p;
}

/*
 * No tracing, probes or KASAN here and in nxfs_c_panic(): they keep a record of
 * each function that has not returned, and the test hook never does.
 */
notrace __no_sanitize_address
unsigned char *nxfs_c_alloc(size_t size, size_t align)
{
	bool nofail = nxfs_core_call()->changing;
	size_t need, rounded;
	gfp_t gfp;

	if (!size)
		size = 1;
	if (!align)
		align = 1;
	if (!is_power_of_2(align) || align > PAGE_SIZE)
		return NULL;
	if (unlikely(READ_ONCE(nxfs_panic_after)) &&
	    nxfs_maybe_fail(&nxfs_panic_after)) {
		WRITE_ONCE(nxfs_panic_after, 0);
		if (nxfs_panic_null)
			return NULL;
		nxfs_c_panic("test hook panic_after", 21, 0);
		return NULL;	/* never reached */
	}
	/*
	 * kmalloc guarantees ARCH_KMALLOC_MINALIGN for any size and natural
	 * alignment for power-of-two sizes; round up only when more than the
	 * minimum alignment is asked for (vmalloc memory is page-aligned).
	 */
	need = max(size, align);
	rounded = size;
	if (align > ARCH_KMALLOC_MINALIGN && !is_power_of_2(need)) {
		if (need > (SIZE_MAX >> 1) + 1)
			return NULL;
		rounded = roundup_pow_of_two(need);
	} else if (align > ARCH_KMALLOC_MINALIGN) {
		rounded = need;
	}
	/*
	 * Small allocations (<= PAGE_SIZE) stay in order-0 slab where
	 * __GFP_NOFAIL is always supported without buddy-order warnings.
	 *
	 * Above PAGE_SIZE, Linux's kvmalloc() only falls back to vmalloc()
	 * when (flags & GFP_KERNEL) == GFP_KERNEL. Enforce PF_MEMALLOC_NOFS
	 * via memalloc_nofs_save() (defensively even outside nxfs_lock()) and
	 * pass GFP_KERNEL so current_gfp_context() strips __GFP_FS from both
	 * kmalloc and vmalloc page-table allocations while keeping the
	 * order-0 vmalloc fallback active. Cap __GFP_NOFAIL at
	 * NXFS_NOFAIL_MAX_ALLOC so oversized requests stay fallible.
	 */
	if (rounded <= PAGE_SIZE) {
		gfp = GFP_NOFS | (nofail ? __GFP_NOFAIL : __GFP_NOWARN);
	} else {
		bool must = nofail && rounded <= NXFS_NOFAIL_MAX_ALLOC;

		gfp = GFP_KERNEL | (must ? __GFP_NOFAIL : __GFP_NOWARN);
		if (unlikely(READ_ONCE(nxfs_fail_large_alloc)) && nofail &&
		    !must)
			return NULL;
	}
	if (nxfs_stack_is_low() && nxfs_core_call()->sbi)
		return nxfs_alloc_hand_over(nxfs_core_call()->sbi, rounded, gfp);
	return nxfs_alloc_here(rounded, gfp);
}

NOKPROBE_SYMBOL(nxfs_c_alloc);

void nxfs_c_free(unsigned char *ptr, size_t size, size_t align)
{
	(void)size;
	(void)align;
	kvfree(ptr);
}

/*
 * A panic of the core ends the call, not the task: the task holds sbi->lock,
 * and everything that uses the volume would wait for it until a reboot. The
 * core gives the mount up (`guarded` in lib.rs), and nxfs_unlock() the rest.
 * (Not declared __noreturn: some versions of objtool would then want the caller
 * to end here, and others not.)
 */
notrace __no_sanitize_address
void nxfs_c_panic(const unsigned char *file, size_t len, u32 line)
{
	pr_crit("nxfs: internal error at %.*s:%u: this mount is given up. Please report it with the lines below\n",
		(int)min_t(size_t, len, 200), file, line);
	dump_stack();
	nxfs_try_escape(nxfs_core_call()->stack);
}
NOKPROBE_SYMBOL(nxfs_c_panic);

/*
 * With the option "discard": tell the device about blocks that commits have
 * freed. A few at a time, as a device can take long for each: other calls, and
 * what else waits for this queue, get in between.
 */
struct nxfs_discard_args {
	u64 left;		/* ranges that still wait */
};

static int nxfs_do_discard(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_discard_args *a = opaque;

	a->left = 0;
	if (!sbi->core || !sbi->discard || !READ_ONCE(sbi->writable) ||
	    atomic_read(&sbi->aborted) || atomic_read(&sbi->frozen))
		return 0;
	return nxfs_k_discard_some(sbi->core, NXFS_DISCARD_RANGES, &a->left);
}

static void nxfs_discard_work_fn(struct work_struct *work)
{
	struct nxfs_sb_info *sbi = container_of(to_delayed_work(work),
						struct nxfs_sb_info,
						discard_work);
	struct nxfs_discard_args a;

	if (!nxfs_run_here(sbi, nxfs_do_discard, &a, 0, 0) && a.left)
		queue_delayed_work(sbi->wq, &sbi->discard_work, 1);
}

static void nxfs_commit_work_fn(struct work_struct *work)
{
	struct nxfs_sb_info *sbi = container_of(to_delayed_work(work),
						struct nxfs_sb_info,
						commit_work);
	struct timespec64 ts;
	unsigned long delay;
	int ret, more = 0;
	u64 start;

	if (!READ_ONCE(sbi->writable) || atomic_read(&sbi->aborted) ||
	    atomic_read(&sbi->frozen))
		return;

	ktime_get_coarse_real_ts64(&ts);
	/*
	 * Not under PF_MEMALLOC (WRITE_DESIGN.md, section 8): such a task takes
	 * pages from the emergency reserves instead of reclaiming, and one
	 * batch can be larger than they are. GFP_NOFS | __GFP_NOFAIL reclaims
	 * clean pages itself.
	 */
	nxfs_lock(sbi);
	start = ktime_get_ns();
	if (READ_ONCE(sbi->writable) && !atomic_read(&sbi->aborted) &&
	    !atomic_read(&sbi->frozen) && sbi->core) {
		ret = nxfs_k_commit_batch(sbi->core, ts.tv_sec, ts.tv_nsec);
		if (ret && nxfs_k_is_aborted(sbi->core) == 1)
			nxfs_abort_sb(sbi, ret, "commit_work");
		if (ret) {
			nxfs_note_change(sbi, 0, 0);
		} else {
			ret = nxfs_reclaim_step(sbi, NXFS_RECLAIM_BUDGET, &ts,
						&more);
			if (ret && nxfs_k_is_aborted(sbi->core) == 1)
				nxfs_abort_sb(sbi, ret, "reclaim");
		}
	}
	/* Deleted files take a fifth of the time, or more if there is little. */
	delay = nsecs_to_jiffies(NXFS_RECLAIM_PAUSE * (ktime_get_ns() - start));
	nxfs_unlock(sbi);

	if (READ_ONCE(sbi->discard))
		mod_delayed_work(sbi->wq, &sbi->discard_work, 0);
	if (more && READ_ONCE(sbi->writable) && !atomic_read(&sbi->aborted) &&
	    !atomic_read(&sbi->frozen))
		/* (Also if a change has queued it already, for much later.) */
		mod_delayed_work(sbi->wq, &sbi->commit_work,
				 clamp(delay, 1UL, HZ / 4UL));
}

static void nxfs_inode_init_once(void *obj)
{
	struct nxfs_inode_info *ni = obj;

	inode_init_once(&ni->vfs_inode);
	spin_lock_init(&ni->lock);
	init_rwsem(&ni->wb_sem);
}

static struct inode *nxfs_alloc_inode(struct super_block *sb)
{
	struct nxfs_inode_info *ni;

	ni = alloc_inode_sb(sb, nxfs_inode_cache, GFP_KERNEL);
	if (!ni)
		return NULL;
	ni->pinned_open = false;
	ni->blocks_shrinking = false;
	ni->flush_on_close = false;
	ni->write_reserved = false;
	ni->dirty_pages = 0;
	ni->core_size = 0;
	atomic_set(&ni->lost_runs, 0);
	ni->lost_error = 0;
	ni->flags = 0;
	return &ni->vfs_inode;
}

static void nxfs_free_inode(struct inode *inode)
{
	kmem_cache_free(nxfs_inode_cache, nxfs_i(inode));
}

struct nxfs_release_pin_args {
	u64 ino;
	struct timespec64 ts;
};

static int nxfs_do_release_pin(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_release_pin_args *a = opaque;

	return nxfs_k_release_pin(sbi->core, a->ino,
				  a->ts.tv_sec, a->ts.tv_nsec);
}

static void nxfs_evict_inode(struct inode *inode)
{
	struct super_block *sb = inode->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_inode_info *ni = nxfs_i(inode);
	bool pinned;

	/* Dirty pages are left only for a deleted file or after an abort. */
	truncate_inode_pages_final(&inode->i_data);
	clear_inode(inode);
	WARN_ON_ONCE(ni->dirty_pages);

	spin_lock(&ni->lock);
	pinned = ni->pinned_open;
	ni->pinned_open = false;
	spin_unlock(&ni->lock);

	/*
	 * Also on a read-only mount, after a forced remount: the core writes
	 * nothing there, and would keep the space after a remount read-write.
	 */
	if (pinned && sbi && sbi->core && !nxfs_is_over(sbi)) {
		struct nxfs_release_pin_args args = {
			.ino = inode->i_ino,
		};
		int ret;

		ktime_get_coarse_real_ts64(&args.ts);
		ret = nxfs_run_changing(sbi, nxfs_do_release_pin, &args);
		if (!ret)
			nxfs_arm_commit_work(sbi, HZ / 4);
	}
}

static void nxfs_bump_iversion(struct inode *inode)
{
	if (IS_I_VERSION(inode))
		inode_maybe_inc_iversion(inode, false);
}

static void nxfs_apply_mctime(struct inode *inode,
			      const struct nxfs_k_attr *attr)
{
	inode_set_mtime(inode, attr->mtime_sec, attr->mtime_nsec);
	inode_set_ctime(inode, attr->ctime_sec, attr->ctime_nsec);
}

/* The core may still hold more blocks than the size needs, for a while. */
static void nxfs_apply_blocks(struct inode *inode,
			      const struct nxfs_k_attr *attr)
{
	u64 need = (u64)DIV_ROUND_UP_ULL(attr->size, NXFS_K_BLOCK_SIZE) *
		   (NXFS_K_BLOCK_SIZE / SECTOR_SIZE);

	inode->i_blocks = attr->blocks;
	WRITE_ONCE(nxfs_i(inode)->blocks_shrinking,
		   S_ISREG(inode->i_mode) && attr->blocks > need);
}

/*
 * For file handles. No inode number is used twice, except one that was given
 * out shortly before a crash, and got lost with its file. (With the number:
 * files made in one tick of the clock have the same time.)
 */
static u32 nxfs_generation(const struct nxfs_k_attr *attr)
{
	struct timespec64 made = {
		.tv_sec = attr->btime_sec,
		.tv_nsec = attr->btime_nsec,
	};

	return hash_64((u64)timespec64_to_ns(&made) +
		       attr->ino * GOLDEN_RATIO_64, 32);
}

/* The VFS refuses most of what these flags forbid. */
static void nxfs_apply_flags(struct inode *inode, u64 flags)
{
	unsigned int vfs = 0;

	nxfs_i(inode)->flags = flags;
	if (!S_ISREG(inode->i_mode) && !S_ISDIR(inode->i_mode))
		return;
	if (flags & NXFS_K_INODE_IMMUTABLE)
		vfs |= S_IMMUTABLE;
	if (flags & NXFS_K_INODE_APPEND)
		vfs |= S_APPEND;
	inode_set_flags(inode, vfs, S_IMMUTABLE | S_APPEND);
}

/* Fill a new inode (I_NEW) from the core. */
static int nxfs_apply_attr(struct inode *inode,
			   const struct nxfs_k_attr *attr)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);

	/*
	 * A name leads here, so this is damage. The VFS takes an inode without
	 * a link for deleted, and would drop what is written to it. (Pinned:
	 * nxfs_tmpfile() makes it.)
	 */
	if (!attr->nlink && !ni->pinned_open)
		return -EUCLEAN;
	if ((S_ISCHR(attr->mode) || S_ISBLK(attr->mode)) &&
	    attr->rdev > U32_MAX)
		return -EUCLEAN;
	inode->i_mode = attr->mode;
	if (inode->i_nlink != attr->nlink)
		set_nlink(inode, attr->nlink);
	i_uid_write(inode, attr->uid);
	i_gid_write(inode, attr->gid);
	/* Only these have one: another number there is damage without effect. */
	i_size_write(inode, S_ISREG(attr->mode) || S_ISLNK(attr->mode) ?
				    attr->size : 0);
	ni->core_size = attr->size;
	nxfs_apply_flags(inode, attr->flags);
	ni->btime.tv_sec = attr->btime_sec;
	ni->btime.tv_nsec = attr->btime_nsec;
	inode->i_generation = nxfs_generation(attr);
	nxfs_apply_blocks(inode, attr);
	inode->i_rdev = new_decode_dev((u32)attr->rdev);
	inode_set_atime(inode, attr->atime_sec, attr->atime_nsec);
	nxfs_apply_mctime(inode, attr);

	switch (inode->i_mode & S_IFMT) {
	case S_IFDIR:
		inode->i_op = &nxfs_dir_iops;
		inode->i_fop = &nxfs_dir_fops;
		break;
	case S_IFREG:
		inode->i_op = &nxfs_file_iops;
		inode->i_fop = &nxfs_file_fops;
		inode->i_mapping->a_ops = &nxfs_aops;
		mapping_set_folio_order_range(inode->i_mapping, 0,
					      NXFS_FOLIO_ORDER);
		break;
	case S_IFLNK:
		inode->i_op = &nxfs_symlink_iops;
		break;
	case S_IFCHR:
	case S_IFBLK:
		inode->i_op = &nxfs_special_iops;
		init_special_inode(inode, inode->i_mode, inode->i_rdev);
		break;
	case S_IFIFO:
	case S_IFSOCK:
		inode->i_op = &nxfs_special_iops;
		init_special_inode(inode, inode->i_mode, 0);
		break;
	default:
		return -EUCLEAN;
	}
	return 0;
}

/*
 * The functions below change VFS inodes after a namespace change. They run on
 * the worker, under the same sbi->lock as the core call: write_inode reads the
 * times under it, so it cannot give the core older ones than it has. The
 * caller of the VFS operation holds the inode locks.
 */
static void nxfs_refresh_dir(struct nxfs_sb_info *sbi, struct inode *dir,
			     int nlink_diff, const struct timespec64 *ts)
{
	struct nxfs_k_attr attr;

	if (!nxfs_k_getattr_changing(sbi->core, dir->i_ino, &attr)) {
		if (dir->i_nlink != attr.nlink)
			set_nlink(dir, attr.nlink);
		dir->i_blocks = attr.blocks;
		nxfs_apply_mctime(dir, &attr);
	} else {
		/* The change is made; only its new attributes are unknown. */
		if (nlink_diff > 0)
			inc_nlink(dir);
		else if (nlink_diff < 0)
			drop_nlink(dir);
		inode_set_mtime_to_ts(dir, *ts);
		inode_set_ctime_to_ts(dir, *ts);
	}
	nxfs_bump_iversion(dir);
}

/* @inode got or lost a name at @ts. */
static void nxfs_touch_ctime(struct inode *inode, const struct timespec64 *ts)
{
	inode_set_ctime_to_ts(inode, *ts);
	nxfs_bump_iversion(inode);
}

/*
 * nxfs_iget_any() is going to be called with @attr, which was just read. Under
 * the same sbi->lock: nxfs_hash_made() must know of it.
 */
static u64 nxfs_seen(struct nxfs_sb_info *sbi, const struct nxfs_k_attr *attr)
{
	sbi->highest_ino = max(sbi->highest_ino, attr->ino);
	return sbi->change_seq;
}

/*
 * @attr was read from the core when nxfs_seen() returned @seq. An older inode
 * of the same file may have been written back and evicted since; nobody but
 * us can change the file once we hold the new one (I_NEW). -ESTALE: the file
 * was deleted since. One that was deleted and is still open is returned.
 */
static struct inode *nxfs_iget_any(struct super_block *sb,
				   struct nxfs_k_attr *attr, u64 seq)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct inode *inode;
	int ret = 0;

	inode = iget_locked(sb, attr->ino);
	if (!inode)
		return ERR_PTR(-ENOMEM);
	if (!(inode_state_read_once(inode) & I_NEW))
		return inode;

	nxfs_lock(sbi);
	if (sbi->change_seq != seq) {
		ret = nxfs_k_getattr(sbi->core, inode->i_ino, attr);
		if (ret == -ENOENT || (!ret && !attr->nlink))
			ret = -ESTALE;
	}
	if (!ret)
		ret = nxfs_apply_attr(inode, attr);
	nxfs_unlock(sbi);
	if (ret) {
		iget_failed(inode);
		return ERR_PTR(ret);
	}
	unlock_new_inode(inode);
	return inode;
}

/* The same for a file that has a name, and nobody can take it away now. */
static struct inode *nxfs_iget(struct super_block *sb,
			       struct nxfs_k_attr *attr, u64 seq)
{
	struct inode *inode = nxfs_iget_any(sb, attr, seq);

	if (inode == ERR_PTR(-ESTALE))
		return ERR_PTR(-EUCLEAN);
	if (!IS_ERR(inode) && !inode->i_nlink) {
		/* Deleted, but with a name: a count too low. */
		iput(inode);
		return ERR_PTR(-EUCLEAN);
	}
	return inode;
}

static struct dentry *nxfs_lookup(struct inode *dir, struct dentry *dentry,
				  unsigned int flags)
{
	struct super_block *sb = dir->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_k_attr attr;
	struct inode *inode;
	u64 seq;
	int ret;

	(void)flags;
	nxfs_lock(sbi);
	ret = nxfs_k_lookup(sbi->core, dir->i_ino,
			    (const unsigned char *)dentry->d_name.name,
			    dentry->d_name.len, &attr);
	seq = ret ? 0 : nxfs_seen(sbi, &attr);
	nxfs_unlock(sbi);
	if (ret == -ENOENT)
		return d_splice_alias(NULL, dentry);
	if (ret)
		return ERR_PTR(ret);
	inode = nxfs_iget(sb, &attr, seq);
	if (IS_ERR(inode))
		return ERR_CAST(inode);
	return d_splice_alias(inode, dentry);
}

struct nxfs_fsync_args {
	u64 ino;
	struct timespec64 ts;
};

static int nxfs_do_fsync(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_fsync_args *a = opaque;

	return nxfs_k_fsync(sbi->core, a->ino, a->ts.tv_sec, a->ts.tv_nsec);
}

/*
 * File handles, for NFS, open_by_handle_at(2) and overlayfs. The same number is
 * the same file in another state in each snapshot: so the subvolume is a part.
 */
#define NXFS_FILEID			0xa1
#define NXFS_FILEID_WITH_PARENT		0xa2

struct nxfs_fid {
	__le32 ino[2];
	__le32 subvol[2];
	__le32 generation;
	/* With NXFS_FILEID_WITH_PARENT only: */
	__le32 parent_ino[2];
	__le32 parent_generation;
};

/* (Signed, as the lengths that they are compared with.) */
#define NXFS_FID_WORDS	((int)(offsetof(struct nxfs_fid, parent_ino) / 4))
#define NXFS_FID_WORDS_WITH_PARENT	((int)(sizeof(struct nxfs_fid) / 4))

static void nxfs_fid_put(__le32 *to, u64 v)
{
	to[0] = cpu_to_le32(lower_32_bits(v));
	to[1] = cpu_to_le32(upper_32_bits(v));
}

static u64 nxfs_fid_get(const __le32 *from)
{
	return (u64)le32_to_cpu(from[1]) << 32 | le32_to_cpu(from[0]);
}

static int nxfs_encode_fh(struct inode *inode, __u32 *fh, int *max_len,
			  struct inode *parent)
{
	int words = parent ? NXFS_FID_WORDS_WITH_PARENT : NXFS_FID_WORDS;
	struct nxfs_fid *fid = (struct nxfs_fid *)fh;
	bool fits = *max_len >= words;

	*max_len = words;
	if (!fits)
		return FILEID_INVALID;
	nxfs_fid_put(fid->ino, inode->i_ino);
	nxfs_fid_put(fid->subvol, nxfs_sbi(inode->i_sb)->subvol);
	fid->generation = cpu_to_le32(inode->i_generation);
	if (!parent)
		return NXFS_FILEID;
	nxfs_fid_put(fid->parent_ino, parent->i_ino);
	fid->parent_generation = cpu_to_le32(parent->i_generation);
	return NXFS_FILEID_WITH_PARENT;
}

static struct inode *nxfs_iget_by_handle(struct super_block *sb, u64 ino,
					 u32 generation)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_k_attr attr;
	struct inode *inode;
	u64 seq;
	int ret;

	/* A deleted file that is still open is here, and only here. */
	inode = ilookup(sb, ino);
	if (!inode) {
		nxfs_lock(sbi);
		ret = nxfs_k_getattr(sbi->core, ino, &attr);
		seq = ret ? 0 : nxfs_seen(sbi, &attr);
		nxfs_unlock(sbi);
		/* (A guess can also hit a file that is just being made.) */
		if (ret == -ENOENT ||
		    (!ret && (!attr.nlink ||
			      nxfs_generation(&attr) != generation)))
			return ERR_PTR(-ESTALE);
		if (ret)
			return ERR_PTR(ret);
		inode = nxfs_iget_any(sb, &attr, seq);
		if (IS_ERR(inode))
			return inode;
	}
	/* (Nothing can be done with a directory that was removed.) */
	if (inode->i_generation != generation ||
	    (S_ISDIR(inode->i_mode) && !inode->i_nlink)) {
		iput(inode);
		return ERR_PTR(-ESTALE);
	}
	return inode;
}

static struct dentry *nxfs_fh_to_dentry(struct super_block *sb, struct fid *fh,
					int fh_len, int fh_type)
{
	const struct nxfs_fid *fid = (const struct nxfs_fid *)fh->raw;

	if (!(fh_type == NXFS_FILEID && fh_len >= NXFS_FID_WORDS) &&
	    !(fh_type == NXFS_FILEID_WITH_PARENT &&
	      fh_len >= NXFS_FID_WORDS_WITH_PARENT))
		return NULL;
	if (nxfs_fid_get(fid->subvol) != nxfs_sbi(sb)->subvol)
		return ERR_PTR(-ESTALE);
	return d_obtain_alias(nxfs_iget_by_handle(sb, nxfs_fid_get(fid->ino),
						  le32_to_cpu(fid->generation)));
}

static struct dentry *nxfs_fh_to_parent(struct super_block *sb, struct fid *fh,
					int fh_len, int fh_type)
{
	const struct nxfs_fid *fid = (const struct nxfs_fid *)fh->raw;

	if (fh_type != NXFS_FILEID_WITH_PARENT ||
	    fh_len < NXFS_FID_WORDS_WITH_PARENT)
		return NULL;
	if (nxfs_fid_get(fid->subvol) != nxfs_sbi(sb)->subvol)
		return ERR_PTR(-ESTALE);
	return d_obtain_alias(nxfs_iget_by_handle(sb,
				nxfs_fid_get(fid->parent_ino),
				le32_to_cpu(fid->parent_generation)));
}

static struct dentry *nxfs_get_parent(struct dentry *child)
{
	struct super_block *sb = child->d_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_k_attr attr;
	struct inode *inode;
	u64 seq;
	int ret;

	nxfs_lock(sbi);
	ret = nxfs_k_lookup(sbi->core, d_inode(child)->i_ino,
			    (const unsigned char *)"..", 2, &attr);
	seq = ret ? 0 : nxfs_seen(sbi, &attr);
	nxfs_unlock(sbi);
	if (ret == -ENOENT && !d_inode(child)->i_nlink)
		return ERR_PTR(-ESTALE);
	if (ret)
		return ERR_PTR(ret);
	/* Meanwhile @child can be moved, and its old parent removed. */
	inode = nxfs_iget_any(sb, &attr, seq);
	if (!IS_ERR(inode) && !inode->i_nlink) {
		iput(inode);
		return ERR_PTR(-ESTALE);
	}
	return d_obtain_alias(inode);
}

/* A change that the server of NFS has made, before it answers. */
static int nxfs_commit_metadata(struct inode *inode)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_fsync_args args = { .ino = inode->i_ino };
	int ret;

	if (nxfs_is_over(sbi))
		return -EIO;
	if (sb_rdonly(inode->i_sb))
		return 0;
	ret = sync_inode_metadata(inode, 1);
	if (!ret) {
		ktime_get_coarse_real_ts64(&args.ts);
		ret = nxfs_run_changing(sbi, nxfs_do_fsync, &args);
	}
	return nxfs_is_over(sbi) ? -EIO : ret;
}

static const struct export_operations nxfs_export_ops = {
	.encode_fh = nxfs_encode_fh,
	.fh_to_dentry = nxfs_fh_to_dentry,
	.fh_to_parent = nxfs_fh_to_parent,
	.get_parent = nxfs_get_parent,
	.commit_metadata = nxfs_commit_metadata,
};

static int nxfs_getattr(struct mnt_idmap *idmap, const struct path *path,
			struct kstat *stat, u32 request_mask,
			unsigned int query_flags)
{
	struct inode *inode = d_inode(path->dentry);
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_inode_info *ni = nxfs_i(inode);
	u64 dirty;

	(void)query_flags;
	if (READ_ONCE(ni->blocks_shrinking)) {
		struct nxfs_k_attr attr;

		nxfs_lock(sbi);
		if (!nxfs_k_getattr(sbi->core, inode->i_ino, &attr))
			nxfs_apply_blocks(inode, &attr);
		nxfs_unlock(sbi);
	}
	generic_fillattr(idmap, request_mask, inode, stat);
	/*
	 * Count the pages still to be written, or a new file would look like
	 * one large hole. They may replace old blocks: not more than the size.
	 */
	spin_lock(&ni->lock);
	dirty = ni->dirty_pages;
	spin_unlock(&ni->lock);
	if (dirty) {
		u64 per_page = PAGE_SIZE / SECTOR_SIZE;
		u64 most = DIV_ROUND_UP_ULL(stat->size, PAGE_SIZE) * per_page;

		/* Without the one sector of a file that has no blocks yet. */
		stat->blocks = max_t(u64, stat->blocks,
				     min(round_down(stat->blocks, per_page) +
					 dirty * per_page, most));
	}
	if (request_mask & STATX_BTIME) {
		stat->result_mask |= STATX_BTIME;
		stat->btime = ni->btime;
	}
	generic_fill_statx_attr(inode, stat);
	stat->attributes_mask |= STATX_ATTR_COMPRESSED;
	if (ni->flags & NXFS_K_INODE_COMPRESS)
		stat->attributes |= STATX_ATTR_COMPRESSED;
	return 0;
}

static int nxfs_collect_dir(void *opaque, u64 ino, const unsigned char *name,
			    size_t name_len, u8 type, u64 next)
{
	struct nxfs_dir_batch *batch = opaque;
	struct nxfs_dir_ent_hdr hdr;
	size_t rec_len;

	if (name_len > NAME_MAX) {
		batch->error = -ENAMETOOLONG;
		return 0;
	}
	if (next > (u64)LLONG_MAX - 2) {
		batch->error = -EOVERFLOW;
		return 0;
	}
	rec_len = ALIGN(sizeof(hdr) + name_len, sizeof(u64));
	if (rec_len > batch->cap - batch->used)
		return 0;
	hdr.ino = ino;
	hdr.next = next;
	hdr.name_len = (u16)name_len;
	hdr.type = type <= S_DT_MASK ? type : DT_UNKNOWN;
	hdr.pad = 0;
	memcpy(batch->buf + batch->used, &hdr, sizeof(hdr));
	memcpy(batch->buf + batch->used + sizeof(hdr), name, name_len);
	batch->used += rec_len;
	return 1;
}

/*
 * Collect one batch into a kernel buffer under sbi->lock, then emit to user
 * space unlocked so a copy_to_user page fault never takes mmap_lock while
 * holding sbi->lock (which would invert with read_folio under memory pressure).
 */
static int nxfs_iterate_shared(struct file *file, struct dir_context *ctx)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(file_inode(file)->i_sb);
	unsigned char *buf;
	int ret = 0;

	if (ctx->pos < 2) {
		if (!dir_emit_dots(file, ctx))
			return 0;
		ctx->pos = 2;
	}

	buf = kmalloc(NXFS_DIR_BUF_SIZE, GFP_KERNEL | __GFP_NOWARN);
	if (!buf)
		return -ENOMEM;

	for (;;) {
		struct nxfs_dir_batch batch = {
			.buf = buf,
			.cap = NXFS_DIR_BUF_SIZE,
			.used = 0,
			.error = 0,
		};
		u64 cookie;
		ssize_t emitted;
		size_t off = 0;

		if (ctx->pos < 2)
			break;
		cookie = (u64)ctx->pos - 2;
		nxfs_lock(sbi);
		emitted = nxfs_k_readdir(sbi->core, file_inode(file)->i_ino,
					 cookie, nxfs_collect_dir, &batch);
		nxfs_unlock(sbi);
		if (emitted < 0) {
			ret = (int)emitted;
			break;
		}
		if (!batch.used) {
			ret = batch.error;
			break;
		}
		while (off < batch.used) {
			struct nxfs_dir_ent_hdr hdr;
			const char *name;

			memcpy(&hdr, batch.buf + off, sizeof(hdr));
			name = (const char *)(batch.buf + off + sizeof(hdr));
			if (!dir_emit(ctx, name, hdr.name_len, hdr.ino,
				      hdr.type))
				goto out;
			ctx->pos = (loff_t)(hdr.next + 2);
			off += ALIGN(sizeof(hdr) + hdr.name_len, sizeof(u64));
		}
		if (batch.error) {
			ret = batch.error;
			break;
		}
	}
out:
	kfree(buf);
	return ret;
}

/*
 * Read a locked folio that is not up to date. Past the size the core has, the
 * file reads as zeros: the page cache knows about longer files first. A short
 * read before that is an error, never zeros.
 */
static int nxfs_fill_folio(struct inode *inode, struct folio *folio)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	size_t size = folio_size(folio);
	loff_t pos = folio_pos(folio);
	loff_t eof = i_size_read(inode);
	void *data = folio_address(folio);
	ssize_t got = 0;

	/* All memory has a kernel address, so a folio is one buffer. */
	BUILD_BUG_ON(IS_ENABLED(CONFIG_HIGHMEM));
	nxfs_lock(sbi);
	if (pos < eof)
		got = nxfs_k_read(sbi->core, inode->i_ino, pos, data,
				  min_t(loff_t, size, eof - pos));
	eof = min(eof, nxfs_i(inode)->core_size);
	nxfs_unlock(sbi);
	if (got < 0)
		return got;
	if (got < size && pos + got < eof)
		return -EIO;
	if (got < size)
		memset(data + got, 0, size - got);
	flush_dcache_folio(folio);
	return 0;
}

static int nxfs_read_folio(struct file *file, struct folio *folio)
{
	int ret = nxfs_fill_folio(folio_inode(folio), folio);

	(void)file;
	folio_end_read(folio, !ret);
	return ret;
}

/*
 * A read-ahead request: some folios, and the reads of the device that fill
 * them. It is done when the last of these is.
 */
struct nxfs_ra {
	struct work_struct work;
	atomic_t pending;		/* reads, and one for the submitter */
	bool failed;
	loff_t pos;
	loff_t eof;			/* zeros from here on */
	unsigned int nr;		/* folios */
	unsigned int pages;
	struct folio *folio[NXFS_RA_PAGES];
	u32 crc[NXFS_RA_PAGES];		/* of each page that was mapped */
	DECLARE_BITMAP(mapped, NXFS_RA_PAGES);
};

static void nxfs_ra_done(struct nxfs_ra *ra)
{
	unsigned int f, i = 0;

	/*
	 * A checksum that differs is no error yet. This runs without
	 * sbi->lock: the blocks may have been freed and written anew since
	 * they were looked up. The folio stays not up to date, and the reader
	 * calls nxfs_read_folio(), which finds out.
	 */
	for (f = 0; f < ra->nr; f++) {
		struct folio *folio = ra->folio[f];
		void *data = folio_address(folio);
		unsigned int end = i + folio_nr_pages(folio);
		loff_t left = ra->eof - folio_pos(folio);
		bool ok = !ra->failed;

		/* Data must never end up in another page than its own. */
		if (WARN_ON_ONCE(folio_pos(folio) !=
				 ra->pos + (loff_t)i * PAGE_SIZE))
			ok = false;
		for (; i < end; i++, data += PAGE_SIZE)
			if (ok && test_bit(i, ra->mapped) &&
			    ~crc32c(~0U, data, PAGE_SIZE) != ra->crc[i])
				ok = false;
		if (ok && left < (loff_t)folio_size(folio))
			folio_zero_segment(folio, max(left, 0LL),
					   folio_size(folio));
		flush_dcache_folio(folio);
		folio_end_read(folio, ok);
	}
	kfree(ra);
}

static void nxfs_ra_work(struct work_struct *work)
{
	nxfs_ra_done(container_of(work, struct nxfs_ra, work));
}

static void nxfs_ra_end_io(struct bio *bio)
{
	struct nxfs_ra *ra = bio->bi_private;

	if (bio->bi_status)
		WRITE_ONCE(ra->failed, true);
	bio_put(bio);
	if (atomic_dec_and_test(&ra->pending))
		queue_work(nxfs_read_wq, &ra->work);
}

/* A place in the folios of a request, moving on page by page. */
struct nxfs_ra_at {
	unsigned int folio;
	unsigned int page;		/* in this folio */
};

/* Read @n blocks from @phys on into the pages from @at on. */
static void nxfs_ra_submit(struct nxfs_sb_info *sbi, struct nxfs_ra *ra,
			   struct nxfs_ra_at *at, u64 phys, unsigned int n)
{
	struct bio *bio = bio_alloc(sbi->sb->s_bdev, n,
				    REQ_OP_READ | REQ_RAHEAD, GFP_NOFS);

	bio->bi_iter.bi_sector = (sector_t)phys *
				 (NXFS_K_BLOCK_SIZE / SECTOR_SIZE);
	bio->bi_private = ra;
	bio->bi_end_io = nxfs_ra_end_io;
	while (n) {
		struct folio *folio = ra->folio[at->folio];
		unsigned int take = min_t(unsigned int, n,
					  folio_nr_pages(folio) - at->page);

		bio_add_folio_nofail(bio, folio, take * PAGE_SIZE,
				     at->page * PAGE_SIZE);
		n -= take;
		at->page += take;
		if (at->page == folio_nr_pages(folio)) {
			at->folio++;
			at->page = 0;
		}
	}
	atomic_inc(&ra->pending);
	submit_bio(bio);
}

/* Fill the folios of @ra: under sbi->lock, but without waiting for reads. */
static void nxfs_ra_start(struct inode *inode, struct nxfs_ra *ra)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_ra_at at = {};
	unsigned int i = 0;

	nxfs_lock(sbi);
	ra->eof = min(i_size_read(inode), nxfs_i(inode)->core_size);
	while (i < ra->pages && !READ_ONCE(ra->failed)) {
		loff_t pos = ra->pos + (loff_t)i * PAGE_SIZE;
		struct folio *folio = ra->folio[at.folio];
		size_t want;
		u64 phys;
		int n;

		if (pos >= ra->eof)
			break;
		n = nxfs_k_map(sbi->core, inode->i_ino, pos >> PAGE_SHIFT,
			       ra->pages - i, &phys, ra->crc + i);
		if (n > 0 && !WARN_ON_ONCE(n > ra->pages - i)) {
			/* Perhaps the device does not have them yet. */
			nxfs_io_settle(&sbi->io, phys, n);
			bitmap_set(ra->mapped, i, n);
			nxfs_ra_submit(sbi, ra, &at, phys, n);
			i += n;
			continue;
		}
		/* A hole, inline or compressed data. */
		want = min_t(loff_t, PAGE_SIZE, ra->eof - pos);
		if (n < 0 ||
		    nxfs_k_read(sbi->core, inode->i_ino, pos,
				folio_address(folio) + at.page * PAGE_SIZE,
				want) != want)
			WRITE_ONCE(ra->failed, true);
		i++;
		if (++at.page == folio_nr_pages(folio)) {
			at.folio++;
			at.page = 0;
		}
	}
	nxfs_unlock(sbi);
}

static void nxfs_readahead(struct readahead_control *rac)
{
	/* The folios are locked: reclaim must not come back to us. */
	unsigned int nofs_flags = memalloc_nofs_save();
	struct inode *inode = rac->mapping->host;
	struct folio *folio = readahead_folio(rac);

	if (rac->ra && rac->ra->ra_pages == VM_READAHEAD_PAGES)
		rac->ra->ra_pages = NXFS_RA_WINDOW;
	while (folio) {
		struct nxfs_ra *ra;

		ra = kmalloc(sizeof(*ra),
			     GFP_KERNEL | __GFP_NOWARN | __GFP_NORETRY);
		if (!ra) {
			folio_end_read(folio, !nxfs_fill_folio(inode, folio));
			folio = readahead_folio(rac);
			continue;
		}
		INIT_WORK(&ra->work, nxfs_ra_work);
		atomic_set(&ra->pending, 1);
		ra->failed = false;
		ra->pos = folio_pos(folio);
		ra->nr = 0;
		ra->pages = 0;
		bitmap_zero(ra->mapped, NXFS_RA_PAGES);
		do {
			ra->folio[ra->nr++] = folio;
			ra->pages += folio_nr_pages(folio);
			folio = readahead_folio(rac);
		} while (folio &&
			 ra->pages + folio_nr_pages(folio) <= NXFS_RA_PAGES);
		nxfs_ra_start(inode, ra);
		if (atomic_dec_and_test(&ra->pending))
			nxfs_ra_done(ra);
	}
	memalloc_nofs_restore(nofs_flags);
}

static const char *nxfs_get_link(struct dentry *dentry, struct inode *inode,
				 struct delayed_call *done)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	char *target;
	ssize_t ret;

	if (!dentry)
		return ERR_PTR(-ECHILD);
	target = kmalloc(NXFS_K_MAX_SYMLINK + 1, GFP_NOFS | __GFP_NOWARN);
	if (!target)
		return ERR_PTR(-ENOMEM);
	nxfs_lock(sbi);
	ret = nxfs_k_readlink(sbi->core, inode->i_ino,
			      (unsigned char *)target, NXFS_K_MAX_SYMLINK + 1);
	nxfs_unlock(sbi);
	if (WARN_ON_ONCE(ret > NXFS_K_MAX_SYMLINK))
		ret = -EIO;
	if (ret < 0) {
		kfree(target);
		return ERR_PTR(ret);
	}
	target[ret] = '\0';
	if (strlen(target) != ret) {
		kfree(target);
		return ERR_PTR(-EUCLEAN);
	}
	set_delayed_call(done, kfree_link, target);
	return target;
}

/*
 * Catch-all xattr handler (.prefix = "", matching FUSE): the VFS passes the
 * full attribute name verbatim, so user.*, trusted.*, security.*, nex.* and
 * raw system.posix_acl_* bytes are all readable with FUSE semantics. Any
 * other system.* name is refused: the VFS leaves the checks for those to us.
 * Changes go the same way, but nex.* belongs to other services, and ACLs come
 * through nxfs_set_acl().
 */
static int nxfs_xattr_get(const struct xattr_handler *handler,
			  struct dentry *dentry, struct inode *inode,
			  const char *name, void *buffer, size_t size)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	ssize_t ret;

	(void)handler;
	(void)dentry;
	nxfs_lock(sbi);
	ret = nxfs_k_getxattr(sbi->core, inode->i_ino,
			      (const unsigned char *)name, strlen(name),
			      buffer, size);
	nxfs_unlock(sbi);
	if (ret > INT_MAX)
		return -ERANGE;
	return (int)ret;
}

struct nxfs_xattr_args {
	struct inode *inode;
	const char *name;
	const void *value;	/* NULL: remove it */
	size_t size;
	u32 flags;
	struct timespec64 ts;
};

static int nxfs_do_xattr(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_xattr_args *a = opaque;
	const unsigned char *name = (const unsigned char *)a->name;
	int ret;

	if (a->value)
		ret = nxfs_k_setxattr(sbi->core, a->inode->i_ino, name,
				      strlen(a->name), a->value, a->size,
				      a->flags, a->ts.tv_sec, a->ts.tv_nsec);
	else
		ret = nxfs_k_removexattr(sbi->core, a->inode->i_ino, name,
					 strlen(a->name), a->ts.tv_sec,
					 a->ts.tv_nsec);
	if (!ret)
		nxfs_touch_ctime(a->inode, &a->ts);
	return ret;
}

static int nxfs_xattr_set(const struct xattr_handler *handler,
			  struct mnt_idmap *idmap, struct dentry *dentry,
			  struct inode *inode, const char *name,
			  const void *value, size_t size, int flags)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_xattr_args args = {
		.inode = inode,
		.name = name,
		.value = value,
		.size = size,
		.flags = flags,
	};
	int ret;

	(void)handler;
	(void)idmap;
	(void)dentry;
	ret = nxfs_check_writable(inode->i_sb);
	if (ret)
		return ret;
	if (!strncmp(name, "nex.", 4))
		return -EPERM;
	if (!strncmp(name, XATTR_SYSTEM_PREFIX, XATTR_SYSTEM_PREFIX_LEN))
		return -EOPNOTSUPP;
	ktime_get_coarse_real_ts64(&args.ts);
	ret = nxfs_run_using_space(sbi, nxfs_do_xattr, &args, !value);
	if (!ret)
		nxfs_arm_after_mutation(sbi);
	return ret;
}

static ssize_t nxfs_listxattr(struct dentry *dentry, char *buffer, size_t size)
{
	struct inode *inode = d_inode(dentry);
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	bool trusted = ns_capable_noaudit(&init_user_ns, CAP_SYS_ADMIN);
	ssize_t ret;

	nxfs_lock(sbi);
	ret = nxfs_k_listxattr(sbi->core, inode->i_ino,
			       (unsigned char *)buffer, size, trusted);
	nxfs_unlock(sbi);
	return ret;
}

/*
 * ACLs as they are stored, for a change that brings them along
 * (nxfs_k_next_acls). NULL: stays as it is; a length of 0: removed.
 */
struct nxfs_acl_bytes {
	void *access;
	void *def;
	size_t access_len;
	size_t def_len;
};

/* @acl is not NULL. */
static int nxfs_acl_to_bytes(const struct posix_acl *acl, void **bytes,
			     size_t *len)
{
	*bytes = posix_acl_to_xattr(&init_user_ns, acl, len, GFP_KERNEL);
	return *bytes ? 0 : -ENOMEM;
}

static void nxfs_free_acl_bytes(struct nxfs_acl_bytes *b)
{
	if (b->access_len)
		kvfree(b->access);
	if (b->def_len)
		kvfree(b->def);
}

static int nxfs_pass_acls(struct nxfs_sb_info *sbi,
			  const struct nxfs_acl_bytes *b)
{
	if (!b->access && !b->def)
		return 0;
	return nxfs_k_next_acls(sbi->core, b->access, b->access_len, b->def,
				b->def_len);
}

/* Initial security.* xattrs collected by security_inode_init_security(). */
struct nxfs_init_xattrs {
	struct nxfs_k_xattr items[NXFS_MAX_INIT_XATTRS];
	unsigned int count;
};

static void nxfs_free_init_xattrs(struct nxfs_init_xattrs *x)
{
	unsigned int i;

	for (i = 0; i < x->count; i++) {
		kfree(x->items[i].name);
		kvfree(x->items[i].value);
	}
	x->count = 0;
}

static int nxfs_initxattrs(struct inode *inode,
			   const struct xattr *xattr_array,
			   void *fs_info)
{
	struct nxfs_init_xattrs *dst = fs_info;
	const struct xattr *xattr;

	(void)inode;
	for (xattr = xattr_array; xattr->name != NULL; xattr++) {
		size_t suffix_len = strlen(xattr->name);
		size_t name_len = XATTR_SECURITY_PREFIX_LEN + suffix_len;
		struct nxfs_k_xattr *item;
		char *name;
		void *value = NULL;

		if (!suffix_len || name_len > NAME_MAX)
			return -EINVAL;
		if (dst->count >= NXFS_MAX_INIT_XATTRS)
			return -E2BIG;
		name = kmalloc(name_len + 1, GFP_KERNEL | __GFP_NOWARN);
		if (!name)
			return -ENOMEM;
		memcpy(name, XATTR_SECURITY_PREFIX, XATTR_SECURITY_PREFIX_LEN);
		memcpy(name + XATTR_SECURITY_PREFIX_LEN, xattr->name,
		       suffix_len + 1);
		if (xattr->value_len) {
			value = kvmalloc(xattr->value_len,
					 GFP_KERNEL | __GFP_NOWARN);
			if (!value) {
				kfree(name);
				return -ENOMEM;
			}
			memcpy(value, xattr->value, xattr->value_len);
		}
		item = &dst->items[dst->count++];
		item->name = (const unsigned char *)name;
		item->name_len = name_len;
		item->value = value;
		item->value_len = xattr->value_len;
	}
	return 0;
}

static int nxfs_pass_xattrs(struct nxfs_sb_info *sbi,
			    const struct nxfs_init_xattrs *x)
{
	if (!x->count)
		return 0;
	return nxfs_k_next_xattrs(sbi->core, x->items, x->count);
}

static struct posix_acl *nxfs_get_inode_acl(struct inode *inode, int type,
					    bool rcu)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	const char *name;
	struct posix_acl *acl;
	ssize_t len, got;
	void *buf;

	if (rcu)
		return ERR_PTR(-ECHILD);
	if (type == ACL_TYPE_ACCESS)
		name = XATTR_NAME_POSIX_ACL_ACCESS;
	else if (type == ACL_TYPE_DEFAULT)
		name = XATTR_NAME_POSIX_ACL_DEFAULT;
	else
		return ERR_PTR(-EINVAL);

	nxfs_lock(sbi);
	len = nxfs_k_getxattr(sbi->core, inode->i_ino,
			      (const unsigned char *)name, strlen(name), NULL, 0);
	if (len == -ENODATA || len == 0) {
		nxfs_unlock(sbi);
		return NULL;
	}
	/* No call of Linux could have made a longer one. */
	if (len > XATTR_SIZE_MAX)
		len = -EUCLEAN;
	if (len < 0) {
		nxfs_unlock(sbi);
		return ERR_PTR(len);
	}
	buf = kvmalloc(len, GFP_KERNEL | __GFP_NOWARN);
	if (!buf) {
		nxfs_unlock(sbi);
		return ERR_PTR(-ENOMEM);
	}
	got = nxfs_k_getxattr(sbi->core, inode->i_ino,
			      (const unsigned char *)name, strlen(name), buf,
			      len);
	nxfs_unlock(sbi);
	if (got < 0)
		acl = ERR_PTR(got);
	else
		acl = posix_acl_from_xattr(&init_user_ns, buf, got);
	kvfree(buf);
	return acl;
}

static struct posix_acl *nxfs_get_acl(struct mnt_idmap *idmap,
				      struct dentry *dentry, int type)
{
	(void)idmap;
	return nxfs_get_inode_acl(d_inode(dentry), type, false);
}

static const struct xattr_handler nxfs_xattr_handler = {
	.prefix = "",
	.get = nxfs_xattr_get,
	.set = nxfs_xattr_set,
};

static const struct xattr_handler *const nxfs_xattr_handlers[] = {
	&nxfs_xattr_handler,
	NULL,
};

/* --- File data: page cache and writeback (WRITE_DESIGN.md, section 4) --- */

/*
 * folio->private has a bit for each page of the folio that is to be written
 * and holds a page of the space charge; no PG_private: no such page. Charge
 * and bits change only under the folio lock. writepages moves the charge from
 * the folio to the run, so a page that is written to again while the core
 * still writes its last copy gets a charge of its own.
 *
 * The bits keep a small write into a large folio small. A store through a
 * mapping charges all pages: the kernel then marks the folio dirty as a whole.
 *
 * Somebody else may do that, too: a driver that pinned a page as the target of
 * its I/O (O_DIRECT from another file into our mapping) marks it dirty when it
 * is done, and writeback may have come in between. nxfs_dirty_folio() cannot
 * charge it: it may not sleep, and may run without the folio lock. It leaves a
 * note (PG_checked, which page migration keeps) that all pages of the folio must
 * be written. These are few
 * and paid for their first copy; they can use the reserve
 * (nxfs_do_write_run), and the next write or fault charges them.
 *
 * Splitting a large folio copies PG_dirty to all parts, but PG_checked only to
 * the first; it asks nxfs_release_folio() only if there is a charge. So a dirty
 * folio without a charge is one to be written as a whole, note or not.
 */
static unsigned long nxfs_charged(struct folio *folio)
{
	return folio_test_private(folio) ?
	       (unsigned long)folio_get_private(folio) : 0;
}

static void nxfs_set_charged(struct folio *folio, unsigned long pages)
{
	BUILD_BUG_ON(NXFS_FOLIO_PAGES > BITS_PER_LONG);
	if (folio_test_private(folio)) {
		if (pages)
			folio_change_private(folio, (void *)pages);
		else
			folio_detach_private(folio);
	} else if (pages) {
		folio_attach_private(folio, (void *)pages);
	}
}

/* The pages of @folio that [from, to) touches. */
static unsigned long nxfs_pages_mask(size_t from, size_t to)
{
	return GENMASK((to - 1) >> PAGE_SHIFT, from >> PAGE_SHIFT);
}

/* The pages of @folio in @pages are not to be written any more. */
static void nxfs_uncharge_folio(struct folio *folio, unsigned long pages)
{
	unsigned long had = nxfs_charged(folio);

	nxfs_set_charged(folio, had & ~pages);
	nxfs_uncharge_pages(folio_inode(folio), hweight_long(had & pages));
}

/* Is all of @folio to be written, whatever its bits say? Folio locked. */
static bool nxfs_all_dirty(struct folio *folio)
{
	return folio_test_dirty(folio) &&
	       (folio_test_checked(folio) || !nxfs_charged(folio));
}

static bool nxfs_dirty_folio(struct address_space *mapping,
			     struct folio *folio)
{
	if (folio_test_large(folio))
		folio_set_checked(folio);
	return filemap_dirty_folio(mapping, folio);
}

/*
 * A driver that is done with a pinned page marks the folio dirty only if it is
 * not: it takes a dirty folio to be written as a whole. So this must be true
 * of a folio that is dirty and has pins. Folio locked.
 */
static void nxfs_note_pinned(struct folio *folio)
{
	if (folio_test_large(folio) && folio_maybe_dma_pinned(folio))
		folio_set_checked(folio);
}

static void nxfs_invalidate_folio(struct folio *folio, size_t offset,
				  size_t length)
{
	size_t first = round_up(offset, PAGE_SIZE);
	size_t end = round_down(offset + length, PAGE_SIZE);

	if (first >= end || !nxfs_charged(folio))
		return;
	nxfs_uncharge_folio(folio, nxfs_pages_mask(first, end));
	if (nxfs_charged(folio))
		return;
	/*
	 * Only pages that nobody has changed are left: writing them would take
	 * space that nobody has promised. Unless they are stored to through a
	 * mapping, or by a driver. (No new pin can come: that takes a fault,
	 * which waits for the folio lock.)
	 */
	if (folio_mkclean(folio))
		folio_mark_dirty(folio);
	else if (folio_maybe_dma_pinned(folio))
		nxfs_note_pinned(folio);
	else if (!folio_test_checked(folio))
		folio_cancel_dirty(folio);
}

static bool nxfs_release_folio(struct folio *folio, gfp_t gfp)
{
	(void)gfp;
	/* Charged means dirty, or about to be. */
	return !folio_test_private(folio);
}

/*
 * Before a file grows over @size, in the middle of a page: zero the rest of
 * that page, where a shared mapping may have stored anything. Folio locked.
 *
 * What was stored while the file still had its old size must not come up. So
 * from here until the new size is set, no store may get through: the page
 * tables are write-protected, and the caller keeps the fault that the next
 * store takes waiting, with the folio lock or with invalidate_lock.
 * (pagecache_isize_extended() does nothing when a block is a page.)
 */
static void nxfs_zero_past(struct folio *folio, loff_t size)
{
	/* As in folio_clear_dirty_for_io(): the dirty bit was in the pte. */
	if (folio_mkclean(folio))
		folio_mark_dirty(folio);
	folio_zero_segment(folio, offset_in_folio(folio, size),
			   folio_size(folio));
}

/*
 * Before a file grows over @size, inside a large folio: PG_checked, or a store
 * through a mapping that the kernel has not noted yet, stands for the pages up
 * to @size. Turn it into their bits, or it would count for the new pages, too,
 * which nobody has promised space for. Folio locked; faults wait as above.
 * Returns the pages that it stood for.
 */
static unsigned long nxfs_settle_checked(struct folio *folio, loff_t size)
{
	struct inode *inode = folio_inode(folio);
	unsigned long all, pages;
	unsigned int n;

	if (!folio_test_large(folio) || folio_pos(folio) >= size ||
	    folio_pos(folio) + folio_size(folio) <= size)
		return 0;
	if (folio_mkclean(folio))
		folio_mark_dirty(folio);
	/* (Not dirty: somebody is about to mark it.) */
	if (!nxfs_all_dirty(folio))
		return 0;
	folio_clear_checked(folio);
	all = nxfs_pages_mask(0, size - folio_pos(folio));
	pages = all & ~nxfs_charged(folio);
	n = hweight_long(pages);
	if (!n)
		return all;
	/* They are written in any case (see above). */
	nxfs_space_force_pages(&nxfs_sbi(inode->i_sb)->space, n);
	spin_lock(&nxfs_i(inode)->lock);
	nxfs_i(inode)->dirty_pages += n;
	spin_unlock(&nxfs_i(inode)->lock);
	nxfs_set_charged(folio, nxfs_charged(folio) | pages);
	return all;
}

/*
 * Both for the last folio of @inode, if it is cached. The caller holds
 * invalidate_lock exclusively until it has set the size: a page that is not
 * cached could be faulted in and stored to as well.
 */
static void nxfs_close_last_folio(struct inode *inode, loff_t size)
{
	struct folio *folio;

	if (!size)
		return;
	folio = filemap_lock_folio(inode->i_mapping, (size - 1) >> PAGE_SHIFT);
	if (IS_ERR(folio))
		return;
	if (folio_test_uptodate(folio)) {
		if (offset_in_page(size))
			nxfs_zero_past(folio, size);
		nxfs_settle_checked(folio, size);
	}
	folio_unlock(folio);
	folio_put(folio);
}

/*
 * write_begin() to write_end(): the task holds invalidate_lock; and the pages
 * that got their charge for this write.
 */
#define NXFS_WRITE_GROWS	1UL
#define NXFS_WRITE_PAGES	1

static int nxfs_write_begin(const struct kiocb *iocb,
			    struct address_space *mapping, loff_t pos,
			    unsigned int len, struct folio **foliop,
			    void **fsdata)
{
	struct inode *inode = mapping->host;
	loff_t size = i_size_read(inode);
	unsigned int charged = DIV_ROUND_UP(offset_in_page(pos) + len,
					    PAGE_SIZE);
	unsigned long pages;
	struct folio *folio;
	size_t from, to;
	bool grows;
	int ret;

	(void)iocb;
	/* First, because making room must wait for the locks taken here. */
	if (nxfs_i(inode)->write_reserved)
		ret = nxfs_force_charge_pages(inode, charged);
	else
		ret = nxfs_charge_pages(inode, charged);
	if (ret)
		return ret;
	/* Holding i_rwsem: nobody else changes the size. */
	grows = size && pos > size &&
		pos >> PAGE_SHIFT > (size - 1) >> PAGE_SHIFT;
	if (grows) {
		filemap_invalidate_lock(mapping);
		nxfs_close_last_folio(inode, size);
	}
	folio = __filemap_get_folio(mapping, pos >> PAGE_SHIFT,
				    FGP_WRITEBEGIN | fgf_set_order(len),
				    mapping_gfp_mask(mapping));
	if (IS_ERR(folio)) {
		nxfs_uncharge_pages(inode, charged);
		ret = PTR_ERR(folio);
		goto out_unlock;
	}
	/*
	 * A folio that is dirty as a whole, or that a driver stores into, would be
	 * written as a whole. (Clean, it has no writable mapping, so until it is
	 * unlocked no such pin can come.)
	 */
	if (nxfs_i(inode)->write_reserved && folio_test_large(folio) &&
	    (folio_test_checked(folio) || nxfs_all_dirty(folio) ||
	     folio_maybe_dma_pinned(folio))) {
		nxfs_uncharge_pages(inode, charged);
		folio_unlock(folio);
		folio_put(folio);
		ret = -ENOSPC;
		goto out_unlock;
	}
	/* The caller, too, writes no more than fits into the folio. */
	from = offset_in_folio(folio, pos);
	len = min_t(size_t, len, folio_size(folio) - from);
	to = from + len;
	/* The first bit must not stand for a folio that was dirty as a whole. */
	if (folio_test_large(folio) && nxfs_all_dirty(folio))
		folio_set_checked(folio);
	pages = nxfs_pages_mask(from, to) & ~nxfs_charged(folio);
	nxfs_set_charged(folio, nxfs_charged(folio) | pages);
	nxfs_uncharge_pages(inode, charged - hweight_long(pages));

	if (!folio_test_uptodate(folio) && len != folio_size(folio)) {
		if (folio_pos(folio) >= size || (!from && pos + len >= size)) {
			/* Whatever is not written now is past the end: zeros. */
			folio_zero_segments(folio, 0, from, to,
					    folio_size(folio));
		} else {
			ret = nxfs_fill_folio(inode, folio);
			if (ret) {
				/* It was not up to date, so not dirty either. */
				nxfs_uncharge_folio(folio, ~0UL);
				folio_unlock(folio);
				folio_put(folio);
				goto out_unlock;
			}
			folio_mark_uptodate(folio);
		}
	} else if (folio_test_uptodate(folio) && offset_in_page(size) &&
		   pos >> PAGE_SHIFT == size >> PAGE_SHIFT &&
		   pos + len > size) {
		/* The size moves on inside this page. */
		nxfs_zero_past(folio, size);
	}
	if (pos + len > size && folio_test_uptodate(folio))
		pages &= ~nxfs_settle_checked(folio, size);
	*foliop = folio;
	*fsdata = (void *)(pages << NXFS_WRITE_PAGES |
			   (grows ? NXFS_WRITE_GROWS : 0));
	return 0;

out_unlock:
	if (grows)
		filemap_invalidate_unlock(mapping);
	return ret;
}

static int nxfs_write_end(const struct kiocb *iocb,
			  struct address_space *mapping, loff_t pos,
			  unsigned int len, unsigned int copied,
			  struct folio *folio, void *fsdata)
{
	unsigned long fresh = (unsigned long)fsdata >> NXFS_WRITE_PAGES;
	size_t from = offset_in_folio(folio, pos);
	struct inode *inode = mapping->host;

	(void)iocb;
	BUILD_BUG_ON(NXFS_FOLIO_PAGES + NXFS_WRITE_PAGES > BITS_PER_LONG);
	/* A part of the page would stay undefined: let the caller try again. */
	if (copied < len && !folio_test_uptodate(folio))
		copied = 0;
	if (copied) {
		flush_dcache_folio(folio);
		folio_mark_uptodate(folio);
		/* (Only a reader's pin can have come: see nxfs_write_begin().) */
		if (!nxfs_i(inode)->write_reserved)
			nxfs_note_pinned(folio);
		/* Not folio_mark_dirty(), which means all of its pages. */
		filemap_dirty_folio(mapping, folio);
		/* Under the folio lock: writepages takes the size after it. */
		if (pos + copied > i_size_read(inode))
			i_size_write(inode, pos + copied);
		fresh &= ~nxfs_pages_mask(from, from + copied);
	}
	/* Pages that the copy did not reach have not changed. */
	if (fresh)
		nxfs_uncharge_folio(folio, fresh);
	folio_unlock(folio);
	folio_put(folio);
	if ((unsigned long)fsdata & NXFS_WRITE_GROWS)
		filemap_invalidate_unlock(mapping);
	return copied;
}

static void nxfs_set_times(struct nxfs_k_setattr *req, struct inode *inode)
{
	struct timespec64 atime = inode_get_atime(inode);
	struct timespec64 mtime = inode_get_mtime(inode);
	struct timespec64 ctime = inode_get_ctime(inode);

	req->valid |= NXFS_K_ATTR_ATIME | NXFS_K_ATTR_MTIME | NXFS_K_ATTR_CTIME;
	req->atime_sec = atime.tv_sec;
	req->atime_nsec = atime.tv_nsec;
	req->mtime_sec = mtime.tv_sec;
	req->mtime_nsec = mtime.tv_nsec;
	req->ctime_sec = ctime.tv_sec;
	req->ctime_nsec = ctime.tv_nsec;
}

static struct nxfs_wb_run *nxfs_wb_run_alloc(unsigned int pages, gfp_t gfp)
{
	struct nxfs_wb_run *run;

	run = kvmalloc(size_add(struct_size(run, folio, pages),
				size_mul(sizeof(*run->piece), pages)), gfp);
	if (!run)
		return NULL;
	run->max = pages;
	run->piece = (void *)((char *)run + struct_size(run, folio, pages));
	run->buf = kvmalloc((size_t)pages << PAGE_SHIFT, gfp);
	if (!run->buf) {
		kvfree(run);
		return NULL;
	}
	return run;
}

static void nxfs_wb_run_free(struct nxfs_wb_run *run)
{
	if (run)
		kvfree(run->buf);
	kvfree(run);
}

/* Before a mount becomes writable: writeback may not depend on memory. */
static int nxfs_reserve_wb_run(struct nxfs_sb_info *sbi)
{
	if (!sbi->wb_reserve)
		sbi->wb_reserve = nxfs_wb_run_alloc(NXFS_WB_RESERVE_PAGES,
						    GFP_KERNEL);
	return sbi->wb_reserve ? 0 : -ENOMEM;
}

struct nxfs_write_args {
	struct inode *inode;
	struct nxfs_wb_run *run;
	struct nxfs_k_setattr times;
	struct nxfs_k_attr attr;
	struct timespec64 ts;
};

/*
 * Give one run to the core. If it finds no space although the pages were
 * admitted, blocks freed in the open batch may be the reason: commit. If that
 * does not help, the estimate was wrong: use the reserve, and smaller pieces.
 */
static int nxfs_do_write_run(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_write_args *a = opaque;
	struct nxfs_inode_info *ni = nxfs_i(a->inode);
	struct nxfs_wb_run *run = a->run;
	/* @done bytes are written: @first pieces, and @part of the next one. */
	size_t done = 0, part = 0, step = run->len;
	unsigned int first = 0;
	bool committed = false;
	u32 flags = 0;
	int ret = 0;

	nxfs_set_times(&a->times, a->inode);
	while (first < run->pieces) {
		const struct nxfs_k_piece *p = &run->piece[first];
		size_t n = min_t(size_t, step, p->len - part);
		u32 all = 0;

		if (n == p->len)
			ret = nxfs_k_write_pieces(sbi->core, a->inode->i_ino, p,
						  run->pieces - first,
						  run->buf + done,
						  run->len - done, &a->times,
						  flags, a->ts.tv_sec,
						  a->ts.tv_nsec, &a->attr,
						  &all);
		else
			ret = nxfs_k_write(sbi->core, a->inode->i_ino,
					   p->off + part, run->buf + done, n,
					   &a->times, flags, a->ts.tv_sec,
					   a->ts.tv_nsec, &a->attr);
		if (!ret) {
			ni->core_size = a->attr.size;
			nxfs_apply_blocks(a->inode, &a->attr);
			if (all) {
				while (all--)
					done += run->piece[first++].len;
			} else {
				done += n;
				part += n;
				if (part == p->len) {
					part = 0;
					first++;
				}
			}
			committed = false;
			continue;
		}
		if (ret != -ENOSPC)
			break;
		if (!committed) {
			ret = nxfs_k_commit_batch(sbi->core, a->ts.tv_sec,
						  a->ts.tv_nsec);
			if (ret)
				break;
			committed = true;
		} else if (!flags) {
			flags = NXFS_K_WRITE_PROMISED;
		} else if (n > PAGE_SIZE) {
			step = round_up(n / 2, PAGE_SIZE);
		} else {
			break;
		}
	}
	/* With i_blocks, or stat() would count these pages twice. */
	spin_lock(&ni->lock);
	ni->dirty_pages -= run->admitted;
	spin_unlock(&ni->lock);
	return ret;
}

static int nxfs_submit_run(struct inode *inode, struct nxfs_write_args *args,
			   struct nxfs_wb_run *run)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	unsigned int i;
	int ret;

	if (!run->len)
		return 0;
	args->inode = inode;
	args->run = run;
	args->times.valid = 0;
	ktime_get_coarse_real_ts64(&args->ts);
	ret = nxfs_run_work(sbi, nxfs_do_write_run, args, run->admitted, 0);
	if (nxfs_is_over(sbi))
		ret = -EIO;
	/*
	 * The data of a failed run is lost, as on any other file system: the
	 * error is recorded before the pages stop being under writeback, so
	 * nobody who waited for them can miss it.
	 */
	if (ret) {
		mapping_set_error(inode->i_mapping, ret);
		WRITE_ONCE(nxfs_i(inode)->lost_error, ret);
		atomic_inc_return(&nxfs_i(inode)->lost_runs);
		/* The program may be gone: then the log is all that tells of it. */
		if (!nxfs_is_over(sbi))
			pr_err_ratelimited("nxfs (%s): inode %lu: error %d writing %zu bytes at %lld, data lost\n",
					   inode->i_sb->s_id, inode->i_ino, ret,
					   (size_t)run->len,
					   (loff_t)run->piece[0].off);
	}
	/* Also after an error: the first part of the run may be in the core. */
	nxfs_arm_after_mutation(sbi);
	for (i = 0; i < run->nr; i++) {
		folio_end_writeback(run->folio[i]);
		folio_put(run->folio[i]);
	}
	run->nr = 0;
	run->admitted = 0;
	run->pages = 0;
	run->pieces = 0;
	run->len = 0;
	return ret;
}

/*
 * Copy the pages of @folio, locked and under writeback, that are to be written
 * into @run, and write the run when it is full. The folio stays under writeback
 * until the core has them all.
 */
static int nxfs_write_folio(struct inode *inode, struct nxfs_write_args *args,
			    struct nxfs_wb_run *run, struct folio *folio)
{
	loff_t size = i_size_read(inode);
	unsigned long charged = nxfs_charged(folio);
	bool all = folio_test_checked(folio) || !charged;
	unsigned int i, nr = folio_nr_pages(folio);
	bool open = false;	/* a page of it waits in @run */
	int ret, error = 0;

	/* Before the copy: what gets dirty from here on is written again. */
	folio_clear_checked(folio);
	nxfs_set_charged(folio, 0);
	for (i = 0; i < nr; i++) {
		loff_t pos = folio_pos(folio) + (loff_t)i * PAGE_SIZE;
		struct nxfs_k_piece *last;
		size_t len;

		if (pos >= size) {
			nxfs_uncharge_pages(inode, hweight_long(charged >> i));
			break;
		}
		if (!all && !(charged & BIT(i)))
			continue;
		last = run->pieces ? &run->piece[run->pieces - 1] : NULL;
		/* (Pages come in order. The core counts on that.) */
		if (last && (pos < last->off + last->len ||
			     run->pages == run->max)) {
			ret = nxfs_submit_run(inode, args, run);
			if (ret)
				error = ret;
			open = false;
			last = NULL;
		}
		len = min_t(loff_t, PAGE_SIZE, size - pos);
		/*
		 * What a mapping stored past the end is not written, and must
		 * not come up when the file grows. writeback_iter() has
		 * write-protected all mappings, before @size was read.
		 */
		if (len < PAGE_SIZE)
			folio_zero_segment(folio, i * PAGE_SIZE + len,
					   (i + 1) * PAGE_SIZE);
		if (last && pos == last->off + last->len)
			last->len += len;
		else
			run->piece[run->pieces++] = (struct nxfs_k_piece){
				.off = pos,
				.len = len,
			};
		run->pages++;
		memcpy_from_folio(run->buf + run->len, folio, i * PAGE_SIZE,
				  len);
		run->len += len;
		if (charged & BIT(i))
			run->admitted++;
		open = true;
	}
	if (open) {
		folio_get(folio);
		run->folio[run->nr++] = folio;
	} else {
		folio_end_writeback(folio);
	}
	return error;
}

/*
 * Collect dirty pages into runs and hand each run to the core. A folio is
 * locked only while it is copied, or, when the run is full, while that is
 * written (the core takes no folio lock).
 *
 * Two tasks may write the same file and wait for each other's pages. Both take
 * them in ascending order and only WB_SYNC_ALL, which never wraps around,
 * waits: no cycle.
 */
static int nxfs_writepages(struct address_space *mapping,
			   struct writeback_control *wbc)
{
	struct inode *inode = mapping->host;
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_inode_info *ni = nxfs_i(inode);
	struct nxfs_write_args args;
	struct nxfs_wb_run *run;
	struct folio *folio = NULL;
	unsigned int nofs, pages;
	bool reserve = false;
	int ret, error = 0;

	down_read(&ni->wb_sem);
	/* (Too small a run is written in parts.) */
	pages = clamp_t(unsigned long, READ_ONCE(ni->dirty_pages),
			NXFS_WB_MIN_PAGES, NXFS_WB_PAGES);
	nofs = memalloc_nofs_save();
	run = nxfs_wb_run_alloc(pages, GFP_KERNEL | __GFP_NOWARN |
				__GFP_NORETRY);
	if (!run) {
		mutex_lock(&sbi->wb_reserve_lock);
		run = sbi->wb_reserve;
		reserve = true;
	}
	run->nr = 0;
	run->admitted = 0;
	run->pages = 0;
	run->pieces = 0;
	run->len = 0;

	while ((folio = writeback_iter(mapping, wbc, folio, &error))) {
		folio_start_writeback(folio);
		ret = nxfs_write_folio(inode, &args, run, folio);
		if (ret)
			error = ret;
		folio_unlock(folio);
	}
	ret = nxfs_submit_run(inode, &args, run);
	if (!error)
		error = ret;

	if (reserve)
		mutex_unlock(&sbi->wb_reserve_lock);
	else
		nxfs_wb_run_free(run);
	memalloc_nofs_restore(nofs);
	up_read(&ni->wb_sem);
	return error;
}

static const struct address_space_operations nxfs_aops = {
	.read_folio = nxfs_read_folio,
	.readahead = nxfs_readahead,
	.writepages = nxfs_writepages,
	.dirty_folio = nxfs_dirty_folio,
	.write_begin = nxfs_write_begin,
	.write_end = nxfs_write_end,
	.invalidate_folio = nxfs_invalidate_folio,
	.release_folio = nxfs_release_folio,
	.migrate_folio = filemap_migrate_folio,
	.error_remove_folio = generic_error_remove_folio,
	/* No direct_IO, bmap or swap_activate: refused. */
};

/*
 * Write [start, end] and wait. An error counts if it came after lost_runs was
 * @since, whoever wrote the pages. What the mapping keeps for fsync() cannot tell:
 * an fsync() of somebody else clears the flags, and an old error that nobody has
 * asked for hides the next one, and would fail calls that lose nothing.
 */
static int nxfs_flush_since(struct address_space *mapping, loff_t start,
			    loff_t end, int since)
{
	struct nxfs_inode_info *ni = nxfs_i(mapping->host);
	int ret = filemap_fdatawrite_range(mapping, start, end);

	filemap_fdatawait_range_keep_errors(mapping, start, end);
	if (!ret && atomic_read_acquire(&ni->lost_runs) != since)
		ret = READ_ONCE(ni->lost_error);
	return ret;
}

static int nxfs_flush_range(struct address_space *mapping, loff_t start,
			    loff_t end)
{
	return nxfs_flush_since(mapping, start, end,
				atomic_read(&nxfs_i(mapping->host)->lost_runs));
}

/*
 * A write inside one page for which there is no space, with nxfs_make_room()
 * tried. If fallocate() has reserved the blocks, the write must not fail: only
 * tree nodes are new, and for them the core has a reserve. But that is small, so
 * nothing is promised: the page is written at once, and the writer waits for it.
 * Nor may the rest of its folio be written with it, for which nothing is
 * reserved: see nxfs_write_begin(). Under the inode lock.
 */
static ssize_t nxfs_write_reserved(struct kiocb *iocb, struct iov_iter *from)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_inode_info *ni = nxfs_i(inode);
	struct address_space *mapping = inode->i_mapping;
	loff_t pos = iocb->ki_pos, size = i_size_read(inode);
	ssize_t wrote;
	int ret, since;

	nxfs_lock(sbi);
	ret = nxfs_k_write_is_reserved(sbi->core, inode->i_ino, (u64)pos,
				       iov_iter_count(from));
	nxfs_unlock(sbi);
	if (ret <= 0)
		return ret ? ret : -ENOSPC;
	/*
	 * What a mapping has stored in the folio had its space, and goes first.
	 * (If that fails, fsync() reports it. It is no error of this write.)
	 */
	nxfs_flush_range(mapping, pos, pos + iov_iter_count(from) - 1);
	since = atomic_read(&ni->lost_runs);
	ni->write_reserved = true;
	wrote = __generic_file_write_iter(iocb, from);
	ni->write_reserved = false;
	if (wrote <= 0)
		return wrote;
	ret = nxfs_flush_since(mapping, pos, pos + wrote - 1, since);
	if (!ret)
		return wrote;
	/* Refused, so neither its data nor its size may stay. */
	filemap_invalidate_lock(mapping);
	if (i_size_read(inode) > size && READ_ONCE(ni->core_size) <= size)
		i_size_write(inode, size);
	invalidate_inode_pages2_range(mapping, pos >> PAGE_SHIFT,
				      pos >> PAGE_SHIFT);
	filemap_invalidate_unlock(mapping);
	iocb->ki_pos = pos;
	iov_iter_revert(from, wrote);
	return ret;
}

/*
 * __generic_file_write_iter(), under the inode lock. Space is promised for a
 * folio at a time. If that is too much, take what there is page by page: a
 * file can fill the volume.
 */
static ssize_t nxfs_write_pieces(struct kiocb *iocb, struct iov_iter *from)
{
	ssize_t done = __generic_file_write_iter(iocb, from), wrote;
	bool tried;

	if (done != -ENOSPC)
		return done;
	/* (A write inside one page was refused just now.) */
	tried = offset_in_page(iocb->ki_pos) + iov_iter_count(from) <=
		PAGE_SIZE;
	for (done = 0; iov_iter_count(from);) {
		size_t left = iov_iter_count(from);
		size_t piece = min_t(size_t, left, PAGE_SIZE -
				     offset_in_page(iocb->ki_pos));

		iov_iter_truncate(from, piece);
		wrote = tried ? -ENOSPC :
				__generic_file_write_iter(iocb, from);
		if (wrote == -ENOSPC)
			wrote = nxfs_write_reserved(iocb, from);
		iov_iter_reexpand(from, left - max_t(ssize_t, wrote, 0));
		if (wrote <= 0)
			return done ? done : wrote;
		done += wrote;
		if (wrote < piece)
			break;
	}
	return done;
}

/*
 * O_DIRECT goes through the page cache: copy on write and the checksums need
 * pages that nobody changes meanwhile. A read is a normal read.
 */
static ssize_t nxfs_read_iter(struct kiocb *iocb, struct iov_iter *to)
{
	if (unlikely(READ_ONCE(nxfs_sbi(file_inode(iocb->ki_filp)->i_sb)->gone)))
		return -EIO;
	iocb->ki_flags &= ~IOCB_DIRECT;
	return generic_file_read_iter(iocb, to);
}

static ssize_t nxfs_splice_read(struct file *in, loff_t *ppos,
				struct pipe_inode_info *pipe, size_t len,
				unsigned int flags)
{
	if (unlikely(READ_ONCE(nxfs_sbi(file_inode(in)->i_sb)->gone)))
		return -EIO;
	return filemap_splice_read(in, ppos, pipe, len, flags);
}

/*
 * A write with O_DIRECT is on the device when it returns, and says if not. The core
 * has the data when the pages are written back. Its writes to the device are not
 * complete then, and else only the next commit would learn that one has failed.
 */
static int nxfs_write_through(struct kiocb *iocb, size_t len, int since)
{
	struct address_space *mapping = iocb->ki_filp->f_mapping;
	struct nxfs_sb_info *sbi = nxfs_sbi(mapping->host->i_sb);
	loff_t start = iocb->ki_pos - len, end = iocb->ki_pos - 1;
	int ret = nxfs_flush_since(mapping, start, end, since);
	u64 sent;

	if (!ret) {
		nxfs_lock(sbi);
		nxfs_io_send(&sbi->io);
		sent = sbi->io.sent;
		nxfs_unlock(sbi);
		ret = nxfs_io_wait_sent(&sbi->io, sent);
		/* Then it can have been dropped instead of sent. */
		if (!ret && nxfs_is_over(sbi))
			ret = -EIO;
	}
	/* Such a program has its own cache. */
	if (!ret)
		invalidate_mapping_pages(mapping, start >> PAGE_SHIFT,
					 end >> PAGE_SHIFT);
	return ret;
}

static ssize_t nxfs_write_iter(struct kiocb *iocb, struct iov_iter *from)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	bool direct = iocb->ki_flags & IOCB_DIRECT;
	ssize_t ret = nxfs_check_writable(inode->i_sb);
	int err, since = atomic_read(&nxfs_i(inode)->lost_runs);

	if (ret)
		return ret;
	iocb->ki_flags &= ~IOCB_DIRECT;
	/* Locked once: no other write comes between, and O_APPEND stays put. */
	inode_lock(inode);
	/* (It can have become so after the file was opened.) */
	ret = IS_IMMUTABLE(inode) ? -EPERM : generic_write_checks(iocb, from);
	if (ret > 0)
		ret = nxfs_write_pieces(iocb, from);
	inode_unlock(inode);
	if (ret > 0 && direct) {
		err = nxfs_write_through(iocb, ret, since);
		if (err)
			return err;
	}
	if (ret > 0)
		ret = generic_write_sync(iocb, ret);
	return ret;
}

/*
 * A program that empties a file and writes it anew, without fsync, leaves an
 * empty or short file if the machine stops before writeback. As ext4 does,
 * start writing at close; nxfs_rename() covers the other way to save a file.
 */
static int nxfs_release(struct inode *inode, struct file *file)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);

	if ((file->f_mode & FMODE_WRITE) && READ_ONCE(ni->flush_on_close)) {
		WRITE_ONCE(ni->flush_on_close, false);
		filemap_flush(inode->i_mapping);
	}
	return 0;
}

/*
 * A flag says that only a later version knows what is in the file. Every call
 * of the core refuses it, but a write is accepted before the core is asked.
 */
static int nxfs_file_open(struct inode *inode, struct file *file)
{
	if (nxfs_i(inode)->flags & NXFS_K_INODE_NEEDS)
		return -EOPNOTSUPP;
	file->f_mode |= FMODE_CAN_ODIRECT; /* nxfs_write_iter() */
	return 0;
}

/* Round [start, end) out to whole NXFS_FOLIO_SIZE boundaries (inclusive hi). */
static void nxfs_folio_bounds(loff_t start, loff_t end, loff_t *lo, loff_t *hi)
{
	*lo = (loff_t)round_down((u64)start, NXFS_FOLIO_SIZE);
	if ((u64)end >= (u64)LLONG_MAX - NXFS_FOLIO_SIZE)
		*hi = LLONG_MAX;
	else
		*hi = (loff_t)round_up((u64)end, NXFS_FOLIO_SIZE) - 1;
}

/*
 * Unmap shared PTEs covering whole folios around [start, end) and flush them.
 * Caller holds invalidate_lock exclusively so page_mkwrite cannot re-fault
 * and re-dirty pages before the core operation finishes.
 */
static int nxfs_unmap_and_flush(struct address_space *mapping, loff_t start,
				loff_t end)
{
	loff_t lo, hi;

	nxfs_folio_bounds(start, end, &lo, &hi);
	unmap_mapping_range(mapping, lo, hi == LLONG_MAX ? 0 : (hi - lo + 1),
			    0);
	return nxfs_flush_range(mapping, lo, hi);
}

/*
 * The core has changed [start, end), which nxfs_unmap_and_flush() has written:
 * reads take it from there again. A folio that a driver has made dirty since then
 * cannot be invalidated, and leaves the file as a truncated one does; only whole
 * ones, for a part would become zeros. Under the locks of a range operation.
 */
static void nxfs_drop_cached(struct inode *inode, loff_t start, loff_t end)
{
	loff_t lo, hi;

	/* (The calls below would take it for all of the file.) */
	if (end <= start)
		return;
	if (!invalidate_inode_pages2_range(inode->i_mapping,
					   start >> PAGE_SHIFT,
					   (end - 1) >> PAGE_SHIFT))
		return;
	nxfs_folio_bounds(start, end, &lo, &hi);
	if (hi == LLONG_MAX)
		truncate_pagecache(inode, lo);
	else
		truncate_pagecache_range(inode, lo, hi);
}

/*
 * The core learns of a file that has grown only when the pages at its new end
 * are written. Until then it ends the file too early, also for a range before
 * those pages that has no dirty page itself (a hole). Write them, so that the
 * core knows the file up to @end. The caller holds the inode lock.
 */
static int nxfs_settle_size(struct inode *inode, loff_t end)
{
	end = min(end, i_size_read(inode));
	if (READ_ONCE(nxfs_i(inode)->core_size) >= end)
		return 0;
	return nxfs_flush_range(inode->i_mapping,
				(loff_t)round_down((u64)end - 1, PAGE_SIZE),
				LLONG_MAX);
}

/*
 * Before a call that gives the core a file size of @end at once. The core has only
 * the size up to which data was written back. If cached data in front of @end has not
 * gone there, a crash would leave zeros in a file of the right size: write it first.
 * (Data in front of the core's size can still be missing after a crash without fsync(),
 * as on other file systems.)
 * The caller holds the inode lock.
 */
static int nxfs_data_before_size(struct inode *inode, loff_t end)
{
	loff_t from = READ_ONCE(nxfs_i(inode)->core_size);

	end = min(end, i_size_read(inode));
	if (from >= end)
		return 0;
	return nxfs_flush_range(inode->i_mapping, from, end - 1);
}

static loff_t nxfs_llseek(struct file *file, loff_t offset, int whence)
{
	struct inode *inode = file_inode(file);
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	u64 found = 0;
	int ret;

	if (whence != SEEK_DATA && whence != SEEK_HOLE)
		return generic_file_llseek(file, offset, whence);
	if (offset < 0)
		return -ENXIO;

	inode_lock_shared(inode);
	if (offset >= i_size_read(inode)) {
		ret = -ENXIO;
		goto out_unlock;
	}
	if (mapping_tagged(inode->i_mapping, PAGECACHE_TAG_DIRTY) ||
	    mapping_tagged(inode->i_mapping, PAGECACHE_TAG_WRITEBACK)) {
		if (atomic_read(&sbi->aborted)) {
			ret = -EIO;
			goto out_unlock;
		}
		ret = nxfs_flush_range(inode->i_mapping,
				       (loff_t)round_down((u64)offset,
							  PAGE_SIZE),
				       LLONG_MAX);
		if (ret)
			goto out_unlock;
	}
	nxfs_lock(sbi);
	ret = nxfs_k_seek(sbi->core, inode->i_ino, (u64)offset,
			  whence == SEEK_HOLE, &found);
	nxfs_unlock(sbi);
	if (ret)
		goto out_unlock;
	if (found > (u64)inode->i_sb->s_maxbytes) {
		ret = -EOVERFLOW;
		goto out_unlock;
	}
	inode_unlock_shared(inode);
	return vfs_setpos(file, (loff_t)found, inode->i_sb->s_maxbytes);

out_unlock:
	inode_unlock_shared(inode);
	return ret;
}

struct nxfs_fallocate_args {
	struct inode *inode;
	u32 mode;
	u64 off;
	u64 len;
	struct timespec64 ts;
	struct nxfs_k_attr out;
};

static int nxfs_do_fallocate(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_fallocate_args *a = opaque;
	struct inode *inode = a->inode;
	struct nxfs_inode_info *ni = nxfs_i(inode);
	int ret;

	ret = nxfs_k_fallocate(sbi->core, inode->i_ino, a->mode, a->off,
			       a->len, a->ts.tv_sec, a->ts.tv_nsec, &a->out);
	/* The first steps of a call that failed are done all the same. */
	if (ret && nxfs_k_getattr_changing(sbi->core, inode->i_ino, &a->out))
		return ret;
	ni->core_size = a->out.size;
	nxfs_apply_blocks(inode, &a->out);
	if (ret) {
		struct timespec64 at = {
			.tv_sec = a->out.ctime_sec,
			.tv_nsec = a->out.ctime_nsec,
		}, now = inode_get_ctime(inode);

		if (timespec64_compare(&at, &now) <= 0)
			return ret;
	}
	inode_set_ctime(inode, a->out.ctime_sec, a->out.ctime_nsec);
	if (a->mode & (NXFS_K_FALLOC_PUNCH_HOLE | NXFS_K_FALLOC_ZERO_RANGE))
		inode_set_mtime(inode, a->out.mtime_sec, a->out.mtime_nsec);
	nxfs_bump_iversion(inode);
	return ret;
}

/*
 * How far one call goes: @most bytes, and the hole at the start of what is
 * @left, however long that is. @other: a file that has to have the hole too.
 */
static int nxfs_range_step(struct nxfs_sb_info *sbi, struct inode *inode,
			   u64 off, struct inode *other, u64 other_off,
			   u64 left, u64 most, u64 *step)
{
	u64 hole = 0, second = 0;
	int ret = 0;

	*step = left;
	if (left <= most)
		return 0;
	nxfs_lock(sbi);
	ret = nxfs_k_unmapped(sbi->core, inode->i_ino, off, left, &hole);
	if (!ret && other) {
		ret = nxfs_k_unmapped(sbi->core, other->i_ino, other_off, left,
				      &second);
		hole = min(hole, second);
	}
	nxfs_unlock(sbi);
	if (!ret && left - hole > most)
		*step = hole + most;
	return ret;
}

static long nxfs_fallocate(struct file *file, int mode, loff_t offset,
			   loff_t len)
{
	struct inode *inode = file_inode(file);
	struct super_block *sb = inode->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_inode_info *ni = nxfs_i(inode);
	struct address_space *mapping = inode->i_mapping;
	bool punch = (mode & FALLOC_FL_PUNCH_HOLE) != 0;
	bool zero = (mode & FALLOC_FL_ZERO_RANGE) != 0;
	bool keep = (mode & FALLOC_FL_KEEP_SIZE) != 0;
	bool changed = false;
	loff_t end, cur, size;
	int ret;

	if ((mode & ~NXFS_FALLOC_SUPPORTED) || (punch && (zero || !keep)))
		return -EOPNOTSUPP;
	if (offset < 0 || len <= 0)
		return -EINVAL;
	if (offset > sb->s_maxbytes || len > sb->s_maxbytes - offset)
		return -EFBIG;
	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	end = offset + len;

	inode_lock(inode);
	ret = nxfs_check_writable(sb);
	if (ret)
		goto out_unlock;
	if (!S_ISREG(inode->i_mode)) {
		ret = -EINVAL;
		goto out_unlock;
	}
	size = i_size_read(inode);
	if (!keep && end > size) {
		ret = inode_newsize_ok(inode, end);
		if (ret)
			goto out_unlock;
	}
	ret = file_remove_privs(file);
	if (ret)
		goto out_unlock;
	inode_dio_wait(inode);

	if (punch || zero) {
		loff_t lo, hi;

		nxfs_folio_bounds(offset, end, &lo, &hi);
		ret = nxfs_flush_range(mapping, lo, hi);
	} else if (offset < size) {
		ret = nxfs_flush_range(mapping, offset, min(end, size) - 1);
	}
	if (!ret && !keep && end > size)
		ret = nxfs_data_before_size(inode, end);
	if (ret)
		goto out_unlock;

	for (cur = offset; cur < end;) {
		u64 left = (u64)(end - cur);
		u64 most = NXFS_K_RANGE_MAX - ((u64)cur & (PAGE_SIZE - 1));
		u64 step = left <= NXFS_K_RANGE_MAX ? left : most;
		loff_t piece_end;
		u32 kmode = 0;
		u64 piece_blocks, calls;
		struct nxfs_fallocate_args args = {
			.inode = inode,
			.off = (u64)cur,
		};
		bool retried = false;

		if (fatal_signal_pending(current)) {
			ret = -EINTR;
			break;
		}
		cond_resched();
		if (punch)
			kmode = NXFS_K_FALLOC_PUNCH_HOLE |
				NXFS_K_FALLOC_KEEP_SIZE;
		else if (zero)
			kmode = NXFS_K_FALLOC_ZERO_RANGE;
		if (keep || step < left)
			kmode |= NXFS_K_FALLOC_KEEP_SIZE;
		args.mode = kmode;

		/* (A hole in front of it needs nothing.) */
		piece_blocks = DIV_ROUND_UP_ULL((u64)cur + step, PAGE_SIZE) -
			       ((u64)cur >> PAGE_SHIFT);
		if (punch) {
			ret = nxfs_range_step(sbi, inode, cur, NULL, 0, left,
					      most, &step);
			if (ret)
				break;
		}
		piece_end = cur + step;
		if (punch)
			calls = DIV_ROUND_UP_ULL(piece_blocks,
						 16 * NXFS_CALL_CHARGE) +
				NXFS_RECLAIM_CALLS;
		else
			calls = DIV_ROUND_UP_ULL(piece_blocks * 2,
						 NXFS_CALL_CHARGE) +
				NXFS_RECLAIM_CALLS;

		for (;;) {
			ret = nxfs_reserve_calls(sbi, calls, punch);
			if (ret)
				break;
			filemap_invalidate_lock(mapping);
			if (punch || zero) {
				ret = nxfs_unmap_and_flush(mapping, cur,
							   piece_end);
				/* What was dirty can now be in the hole. */
				if (!ret && punch) {
					ret = nxfs_range_step(sbi, inode, cur,
							      NULL, 0, step,
							      most, &step);
					piece_end = cur + step;
				}
				if (ret) {
					nxfs_space_drop_calls(&sbi->space,
							      calls);
					filemap_invalidate_unlock(mapping);
					break;
				}
			}
			down_write(&ni->wb_sem);
			args.len = step;
			ktime_get_coarse_real_ts64(&args.ts);
			ret = nxfs_run_work(sbi, nxfs_do_fallocate, &args, 0,
					    calls);
			changed = true;
			if (!ret) {
				loff_t old = i_size_read(inode);

				if (!punch &&
				    !(kmode & NXFS_K_FALLOC_KEEP_SIZE) &&
				    (loff_t)args.out.size > old) {
					nxfs_close_last_folio(inode, old);
					i_size_write(inode, args.out.size);
				}
			}
			if (punch || zero)
				nxfs_drop_cached(inode, cur, piece_end);
			up_write(&ni->wb_sem);
			filemap_invalidate_unlock(mapping);
			if (ret == -ENOSPC && !retried) {
				retried = true;
				nxfs_make_room(sbi, inode, true,
					       calls * NXFS_CALL_CHARGE);
				continue;
			}
			break;
		}
		if (ret)
			break;
		cur = piece_end;
	}
	if (changed)
		nxfs_arm_after_mutation(sbi);
out_unlock:
	inode_unlock(inode);
	if (!ret && ((file->f_flags & O_DSYNC) || IS_SYNC(inode)))
		ret = vfs_fsync_range(file, offset, end - 1, 1);
	return ret;
}

struct nxfs_clone_args {
	struct inode *src;
	struct inode *dst;
	u64 src_off;
	u64 dst_off;
	u64 len;
	u64 cloned;
	bool dedupe;
	struct timespec64 ts;
	struct nxfs_k_attr out;
};

static int nxfs_do_clone(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_clone_args *a = opaque;
	struct inode *dst = a->dst;
	struct nxfs_inode_info *ni = nxfs_i(dst);
	int ret;

	a->cloned = 0;
	if (a->dedupe) {
		ret = nxfs_k_dedupe_range(sbi->core, a->src->i_ino, a->src_off,
					  dst->i_ino, a->dst_off, a->len,
					  a->ts.tv_sec, a->ts.tv_nsec,
					  &a->cloned, &a->out);
		if (!ret && a->cloned)
			nxfs_apply_blocks(dst, &a->out);
		return ret;
	}
	ret = nxfs_k_clone_range(sbi->core, a->src->i_ino, a->src_off,
				 dst->i_ino, a->dst_off, a->len,
				 a->ts.tv_sec, a->ts.tv_nsec,
				 &a->cloned, &a->out);
	if (ret || !a->cloned)
		return ret;
	ni->core_size = a->out.size;
	nxfs_apply_blocks(dst, &a->out);
	nxfs_apply_mctime(dst, &a->out);
	nxfs_bump_iversion(dst);
	return 0;
}

/*
 * Whether the two ranges have the same data, and how much of it can be shared: *len. The
 * caller holds the inode locks and invalidate_lock of both files, and has written and
 * unmapped the ranges: nobody can change them until it lets go.
 */
static int nxfs_dedupe_prep(struct file *file_in, loff_t pos_in,
			    struct file *file_out, loff_t pos_out, u64 *len,
			    unsigned int remap_flags)
{
	loff_t n = (loff_t)*len;
	int ret;

	ret = generic_remap_file_range_prep(file_in, pos_in, file_out, pos_out,
					    &n, remap_flags);
	*len = (u64)n;
	return ret;
}

static loff_t nxfs_remap_file_range(struct file *file_in, loff_t pos_in,
				    struct file *file_out, loff_t pos_out,
				    loff_t len, unsigned int remap_flags)
{
	struct inode *inode_in = file_inode(file_in);
	struct inode *inode_out = file_inode(file_out);
	struct super_block *sb = inode_out->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_inode_info *ni_out = nxfs_i(inode_out);
	bool dedupe = remap_flags & REMAP_FILE_DEDUP;
	loff_t done = 0;
	int ret;

	if (remap_flags & ~(REMAP_FILE_DEDUP | REMAP_FILE_ADVISORY))
		return -EINVAL;
	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;

	lock_two_nondirectories(inode_in, inode_out);
	ret = nxfs_check_writable(sb);
	if (ret)
		goto out_unlock;
	if (dedupe) {
		/*
		 * The data must not change from the comparison to the end, so
		 * that comes later, for each piece. What it would find out for a
		 * piece only is checked here. (The file system answers for all of
		 * the range: the VFS reports it as done, whatever is returned.)
		 */
		ret = -EINVAL;
		if (pos_in + len > i_size_read(inode_in) ||
		    pos_out + len > i_size_read(inode_out) ||
		    (inode_in == inode_out && pos_in < pos_out + len &&
		     pos_out < pos_in + len))
			goto out_unlock;
	} else {
		ret = generic_remap_file_range_prep(file_in, pos_in, file_out,
						    pos_out, &len, remap_flags);
		if (ret < 0 || !len)
			goto out_unlock;
	}
	ret = nxfs_settle_size(inode_in, pos_in + len);
	if (!ret && dedupe)
		ret = nxfs_settle_size(inode_out, pos_out + len);
	else if (!ret && pos_out + len > i_size_read(inode_out))
		ret = nxfs_data_before_size(inode_out, pos_out);
	if (ret)
		goto out_unlock;

	while (done < len) {
		u64 left = (u64)(len - done);
		u64 step = min_t(u64, left, NXFS_K_RANGE_MAX);
		loff_t cur_in = pos_in + done;
		loff_t cur_out = pos_out + done;
		u64 piece_blocks = DIV_ROUND_UP_ULL((u64)cur_out + step,
						    PAGE_SIZE) -
				   ((u64)cur_out >> PAGE_SHIFT);
		u64 calls = DIV_ROUND_UP_ULL(piece_blocks * 2,
					     NXFS_CALL_CHARGE) +
			    NXFS_RECLAIM_CALLS;
		struct nxfs_clone_args args = {
			.src = inode_in,
			.dst = inode_out,
			.src_off = (u64)cur_in,
			.dst_off = (u64)cur_out,
			.dedupe = dedupe,
		};
		bool retried = false;

		if (fatal_signal_pending(current)) {
			ret = -EINTR;
			break;
		}
		cond_resched();
		if (dedupe) {
			/* What the comparison reads can be on its way. */
			vfs_fadvise(file_in, cur_in, step, POSIX_FADV_WILLNEED);
			vfs_fadvise(file_out, cur_out, step,
				    POSIX_FADV_WILLNEED);
		} else {
			/* The core looks again, and does less if the hole is shorter. */
			ret = nxfs_range_step(sbi, inode_in, cur_in, inode_out,
					      cur_out, left, NXFS_K_RANGE_MAX,
					      &step);
			if (ret)
				break;
		}
		args.len = step;
		for (;;) {
			ret = nxfs_reserve_calls(sbi, calls, false);
			if (ret)
				break;
			filemap_invalidate_lock_two(inode_in->i_mapping,
						    inode_out->i_mapping);
			ret = nxfs_unmap_and_flush(inode_in->i_mapping,
						   cur_in, cur_in + step);
			if (!ret)
				ret = nxfs_unmap_and_flush(inode_out->i_mapping,
							   cur_out,
							   cur_out + step);
			if (!ret && dedupe) {
				ret = nxfs_dedupe_prep(file_in, cur_in,
						       file_out, cur_out, &step,
						       remap_flags);
				args.len = step;
			}
			if (ret || !step) {
				nxfs_space_drop_calls(&sbi->space, calls);
				filemap_invalidate_unlock_two(inode_in->i_mapping,
							      inode_out->i_mapping);
				break;
			}
			down_write(&ni_out->wb_sem);
			ktime_get_coarse_real_ts64(&args.ts);
			ret = nxfs_run_work(sbi, nxfs_do_clone, &args, 0,
					    calls);
			if (!ret && args.cloned) {
				loff_t old = i_size_read(inode_out);

				if ((loff_t)args.out.size > old) {
					nxfs_close_last_folio(inode_out, old);
					i_size_write(inode_out, args.out.size);
				}
				done += args.cloned;
			}
			/*
			 * (After an error, too: a part can be done.) With dedupe the
			 * pages stay right, also one that a driver changes just now.
			 */
			if (!dedupe)
				nxfs_drop_cached(inode_out, cur_out, cur_out +
						 (ret ? step : args.cloned));
			up_write(&ni_out->wb_sem);
			filemap_invalidate_unlock_two(inode_in->i_mapping,
						      inode_out->i_mapping);
			if (ret == -ENOSPC && !retried) {
				retried = true;
				nxfs_make_room(sbi, inode_out, true,
					       calls * NXFS_CALL_CHARGE);
				continue;
			}
			break;
		}
		if (!ret && !step) {
			/*
			 * The rest of a block at the end of only one of the
			 * files; or RLIMIT_FSIZE is inside the next block.
			 */
			if (left >= PAGE_SIZE)
				ret = -EFBIG;
			break;
		}
		/* Not 0: copy_file_range() would take it for the end of file. */
		if (!ret && !args.cloned)
			ret = dedupe ? -EBADE : -EIO;
		if (ret)
			break;
	}
	if (done > 0)
		nxfs_arm_after_mutation(sbi);

out_unlock:
	unlock_two_nondirectories(inode_in, inode_out);
	if (done > 0 &&
	    (!ret || (!dedupe && (remap_flags & REMAP_FILE_CAN_SHORTEN)))) {
		if ((file_out->f_flags & O_DSYNC) || IS_SYNC(inode_out)) {
			int sync_ret = vfs_fsync_range(file_out, pos_out,
						       pos_out + done - 1, 1);

			if (sync_ret)
				return sync_ret;
		}
		return done;
	}
	return ret ? ret : done;
}

/*
 * One store can lie on two pages, and it is only done when both can be written.
 * Making room for one of them writes the other one back, and the next fault is
 * there. With space for one page only, that would go on for ever: a fault that
 * makes room makes it for both. How many more pages that are, if @folio takes
 * the fault and the file has @size bytes.
 */
static unsigned int nxfs_other_side(struct vm_fault *vmf, struct folio *folio,
				    loff_t size)
{
	pgoff_t index = folio->index + folio_page_idx(folio, vmf->page);
	struct folio *other;
	unsigned int n = 1;

	if (offset_in_page(vmf->real_address) >= PAGE_SIZE / 2)
		index++;
	else if (index)
		index--;
	if (folio_contains(folio, index) || index >= DIV_ROUND_UP(size, PAGE_SIZE))
		return 0;
	other = filemap_get_folio(folio->mapping, index);
	if (!IS_ERR(other)) {
		n = folio_nr_pages(other);
		folio_put(other);
	}
	return n;
}

/*
 * The first store to a page of a shared mapping since it was last written
 * back. Runs under mmap_lock or the lock of the mapping, and must neither drop
 * it nor ask for a retry (do_page_mkwrite() knows no VM_FAULT_RETRY).
 *
 * invalidate_lock keeps the size and the page in place against a truncate, so
 * wb_sem is not needed. Nothing waits for writeback: the core gets a copy.
 *
 * The part of the last page past the end is left alone. Zeroing it here would
 * race with a write that extends the file: with the old size in hand, this
 * could wipe what another thread stored, through a mapping that is writable
 * already, after that write. nxfs_zero_past() and writepages do it.
 */
static vm_fault_t nxfs_page_mkwrite(struct vm_fault *vmf)
{
	struct file *file = vmf->vma->vm_file;
	struct address_space *mapping = file->f_mapping;
	struct inode *inode = mapping->host;
	struct super_block *sb = inode->i_sb;
	struct folio *folio = page_folio(vmf->page);
	vm_fault_t fault = VM_FAULT_LOCKED;
	unsigned int need, more, charged = 0;
	unsigned long pages;
	loff_t size;
	int ret;

	/* A freeze waits for us, and the next fault for the thaw. */
	sb_start_pagefault(sb);
	ret = IS_IMMUTABLE(inode) ? -EPERM : nxfs_check_writable(sb);
	if (ret)
		goto out_error;
	file_update_time(file);
again:
	filemap_invalidate_lock_shared(mapping);
	folio_lock(folio);
	/* (Again, under the lock: see nxfs_fileattr_set().) */
	ret = IS_IMMUTABLE(inode) ? -EPERM : nxfs_check_writable(sb);
	if (ret)
		goto out_unlock;
	size = i_size_read(inode);
	if (folio->mapping != mapping ||
	    folio_pos(folio) + folio_page_idx(folio, vmf->page) * PAGE_SIZE >=
	    size) {
		/* Cut off. The next try finds a new page, or gets SIGBUS. */
		fault = VM_FAULT_NOPAGE;
		goto out_unlock;
	}
	if (!folio_test_uptodate(folio)) {
		ret = nxfs_fill_folio(inode, folio);
		if (ret)
			goto out_unlock;
		folio_mark_uptodate(folio);
	}
	/* The kernel marks the whole folio dirty: charge all that is there. */
	pages = nxfs_pages_mask(0, min_t(loff_t, folio_size(folio),
					 size - folio_pos(folio)));
	pages &= ~nxfs_charged(folio);
	need = hweight_long(pages);
	if (need > charged &&
	    (unlikely(READ_ONCE(nxfs_fail_charge) & 2) ||
	     !nxfs_try_charge_pages(inode, need - charged))) {
		more = need - charged + nxfs_other_side(vmf, folio, size);
		/* Making room writes pages back: without these locks. */
		folio_unlock(folio);
		filemap_invalidate_unlock_shared(mapping);
		ret = nxfs_charge_pages(inode, more);
		if (ret)
			goto out_error;
		/* What is too much goes back when the page is dirty. */
		charged += more;
		goto again;
	}
	charged = max(charged, need);
	nxfs_set_charged(folio, nxfs_charged(folio) | pages);
	nxfs_uncharge_pages(inode, charged - need);
	/* The caller does it too, but a freeze may not find the page clean. */
	folio_mark_dirty(folio);
	filemap_invalidate_unlock_shared(mapping);
	sb_end_pagefault(sb);
	return VM_FAULT_LOCKED;

out_unlock:
	folio_unlock(folio);
	filemap_invalidate_unlock_shared(mapping);
out_error:
	nxfs_uncharge_pages(inode, charged);
	sb_end_pagefault(sb);
	/*
	 * Also a task that was killed while it made room gets SIGBUS, not a
	 * retry: a fault in copy_to_user() would come back here for ever, and
	 * never to the user mode where the signal takes effect.
	 */
	return ret ? vmf_fs_error(ret) : fault;
}

static const struct vm_operations_struct nxfs_vm_ops = {
	.fault = filemap_fault,
	.map_pages = filemap_map_pages,
	.page_mkwrite = nxfs_page_mkwrite,
};

static int nxfs_file_mmap_prepare(struct vm_area_desc *desc)
{
	int ret = nxfs_check_writable(file_inode(desc->file)->i_sb);

	if (ret && vma_desc_test_all(desc, VMA_SHARED_BIT, VMA_WRITE_BIT))
		return ret;
	/* After an abort a file open for writing can still be read. */
	if (ret && vma_desc_test_all(desc, VMA_SHARED_BIT, VMA_MAYWRITE_BIT))
		vma_desc_clear_flags(desc, VMA_MAYWRITE_BIT);
	file_accessed(desc->file);
	desc->vm_ops = &nxfs_vm_ops;
	return 0;
}

/*
 * Commit to get space for times: one commit serves many inodes. If it leaves
 * room for a few calls only, there is none for the next inodes, or a look at
 * many files on a full volume would take a commit for each of them.
 */
static int nxfs_commit_for_times(struct nxfs_sb_info *sbi,
				 const struct timespec64 *ts)
{
	int ret;

	if (sbi->times_short)
		return 0;
	ret = nxfs_k_commit_batch(sbi->core, ts->tv_sec, ts->tv_nsec);
	if (ret)
		return ret;
	nxfs_note_change(sbi, 0, 0);
	sbi->times_short = nxfs_space_short(&sbi->space, NXFS_TIMES_ROOM);
	return 0;
}

/* Bring the core's times up to date; the size goes with the data. */
struct nxfs_write_inode_args {
	struct inode *inode;
	struct nxfs_k_setattr req;
	struct nxfs_k_attr attr;
	struct timespec64 ts;
	bool changed;
};

/*
 * The file was only read. Its access time gets space that nobody else needs,
 * or it is not stored: it must not take that of dirty pages, nor the reserve,
 * with which files are deleted on a full volume. Not an error, either.
 */
static int nxfs_store_atime(struct nxfs_sb_info *sbi,
			    struct nxfs_write_inode_args *a)
{
	int ret, tries;

	for (tries = 0; tries < 2; tries++) {
		ret = -ENOSPC;
		/* A reservation: no page can take the space meanwhile. */
		nxfs_space_add_calls(&sbi->space, 1);
		if (!nxfs_space_short(&sbi->space, 0))
			ret = nxfs_k_setattr(sbi->core, a->inode->i_ino,
					     &a->req, a->ts.tv_sec,
					     a->ts.tv_nsec, NULL);
		nxfs_note_change(sbi, 0, 1);
		if (ret != -ENOSPC) {
			a->changed = !ret;
			return ret;
		}
		if (tries || sbi->times_short)
			break;
		ret = nxfs_commit_for_times(sbi, &a->ts);
		if (ret)
			return ret;
	}
	return 0;
}

static int nxfs_do_write_inode(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_write_inode_args *a = opaque;
	struct nxfs_k_setattr *r = &a->req;
	const struct nxfs_k_attr *c = &a->attr;
	u64 ino = a->inode->i_ino;
	int ret;

	/* A remount can have made it read-only since the caller has looked. */
	if (!sbi->writable && !atomic_read(&sbi->aborted))
		return 0;
	ret = nxfs_k_getattr_changing(sbi->core, ino, &a->attr);
	if (ret)
		return ret;
	nxfs_set_times(r, a->inode);
	if (r->atime_sec == c->atime_sec && r->atime_nsec == c->atime_nsec &&
	    r->mtime_sec == c->mtime_sec && r->mtime_nsec == c->mtime_nsec &&
	    r->ctime_sec == c->ctime_sec && r->ctime_nsec == c->ctime_nsec)
		return 0;
	if (sbi->times_short)
		sbi->times_short = nxfs_space_short(&sbi->space,
						    NXFS_TIMES_ROOM);
	if (r->mtime_sec == c->mtime_sec && r->mtime_nsec == c->mtime_nsec &&
	    r->ctime_sec == c->ctime_sec && r->ctime_nsec == c->ctime_nsec)
		return nxfs_store_atime(sbi, a);
	a->changed = true;
	ret = nxfs_k_setattr(sbi->core, ino, r, a->ts.tv_sec, a->ts.tv_nsec,
			     NULL);
	if (ret != -ENOSPC)
		return ret;
	ret = nxfs_commit_for_times(sbi, &a->ts);
	if (ret)
		return ret;
	/*
	 * The file was changed, with space that was accepted before: like its
	 * data, the times may use the reserve.
	 */
	r->valid |= NXFS_K_ATTR_PROMISED;
	ret = nxfs_k_setattr(sbi->core, ino, r, a->ts.tv_sec, a->ts.tv_nsec,
			     NULL);
	if (ret != -ENOSPC)
		return ret;
	ret = nxfs_k_commit_batch(sbi->core, a->ts.tv_sec, a->ts.tv_nsec);
	if (ret)
		return ret;
	return nxfs_k_setattr(sbi->core, ino, r, a->ts.tv_sec, a->ts.tv_nsec,
			      NULL);
}

static int nxfs_write_inode(struct inode *inode, struct writeback_control *wbc)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_write_inode_args args = { .inode = inode };
	int ret;

	(void)wbc;
	if (nxfs_is_over(sbi))
		return -EIO;
	/* Nobody will ask for the times of a deleted file after a crash. */
	if (!READ_ONCE(sbi->writable) || !inode->i_nlink)
		return 0;
	ktime_get_coarse_real_ts64(&args.ts);
	ret = nxfs_run_changing(sbi, nxfs_do_write_inode, &args);
	if (!ret && args.changed)
		nxfs_arm_after_mutation(sbi);
	/* Background writeback drops the result: the next fsync must know. */
	if (ret)
		mapping_set_error(inode->i_mapping, ret);
	return ret;
}

/* --- Names and attributes --- */

enum nxfs_create_kind {
	NXFS_MK_REG,
	NXFS_MK_TMPFILE,	/* without a name */
	NXFS_MK_DIR,
	NXFS_MK_MKNOD,
	NXFS_MK_SYMLINK,
};

struct nxfs_time_args {
	struct timespec64 ts;
};

static int nxfs_do_commit_batch(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_time_args *a = opaque;
	int ret = nxfs_k_commit_batch(sbi->core, a->ts.tv_sec, a->ts.tv_nsec);

	/* Nothing that a panicked call has left goes to the device. */
	if (unlikely(nxfs_k_is_dead(sbi->core)))
		nxfs_io_drop(&sbi->io);
	/*
	 * A call that failed can leave writes behind that no commit waits for.
	 * Nobody needs their blocks, but a frozen device must be at rest.
	 */
	nxfs_io_wait(&sbi->io);
	return ret;
}

/*
 * After a change of names in @dir (and @other): it is durable now with -o
 * dirsync, else within the commit interval. (With -o sync the core commits
 * each call itself.) An error means that the names have changed, but may be as
 * before after a crash.
 */
static int nxfs_names_changed(struct nxfs_sb_info *sbi, struct inode *dir,
			      struct inode *other)
{
	struct nxfs_time_args args;
	int ret;

	if (sbi->sync_mount || !(IS_DIRSYNC(dir) || IS_DIRSYNC(other))) {
		nxfs_arm_after_mutation(sbi);
		return 0;
	}
	ktime_get_coarse_real_ts64(&args.ts);
	ret = nxfs_run_changing(sbi, nxfs_do_commit_batch, &args);
	if (nxfs_is_over(sbi))
		return -EIO;
	/* What a deletion has left to reclaim. */
	nxfs_arm_after_mutation(sbi);
	return ret;
}

struct nxfs_make_args {
	enum nxfs_create_kind kind;
	struct inode *dir;
	const unsigned char *name;
	size_t name_len;
	const unsigned char *target;
	size_t target_len;
	u32 mode;
	u64 rdev;
	u32 uid;
	u32 gid;
	struct timespec64 ts;
	struct nxfs_acl_bytes acls;
	struct nxfs_init_xattrs xattrs;
	struct nxfs_k_attr child_attr;
	struct inode *inode;	/* for the new file */
	bool hashed;
	int inode_ret;
};

/*
 * The core has made the file. Its inode must be in the hash before sbi->lock
 * is released: from then on a file handle, also one that is only a guess, can
 * lead to its number. Numbers are never used twice: it is alone.
 *
 * But on a damaged volume the next number can be too low. Then another task can
 * have an inode with this number, which it is still filling: to wait for it
 * under sbi->lock would be a deadlock. Later, in nxfs_make_node().
 */
static int nxfs_hash_made(struct nxfs_sb_info *sbi, struct nxfs_make_args *a)
{
	struct inode *inode = a->inode;
	int ret;

	inode->i_ino = a->child_attr.ino;
	/* The core has pinned it: nxfs_evict_inode() deletes it. */
	nxfs_i(inode)->pinned_open = a->kind == NXFS_MK_TMPFILE;
	ret = nxfs_apply_attr(inode, &a->child_attr);
	if (ret || a->child_attr.ino <= sbi->highest_ino)
		return ret;
	nxfs_seen(sbi, &a->child_attr);
	a->hashed = true;
	return WARN_ON_ONCE(insert_inode_locked(inode)) ? -EIO : 0;
}

static int nxfs_do_make(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_make_args *a = opaque;
	int ret;

	ret = nxfs_pass_acls(sbi, &a->acls);
	if (ret)
		return ret;
	ret = nxfs_pass_xattrs(sbi, &a->xattrs);
	if (ret) {
		nxfs_k_next_acls(sbi->core, NULL, 0, NULL, 0);
		return ret;
	}
	switch (a->kind) {
	case NXFS_MK_REG:
	case NXFS_MK_TMPFILE:
		ret = nxfs_k_create(sbi->core, a->dir->i_ino, a->name, a->name_len,
				    a->mode, a->uid, a->gid,
				    a->ts.tv_sec, a->ts.tv_nsec,
				    &a->child_attr);
		break;
	case NXFS_MK_DIR:
		ret = nxfs_k_mkdir(sbi->core, a->dir->i_ino, a->name, a->name_len,
				   a->mode, a->uid, a->gid,
				   a->ts.tv_sec, a->ts.tv_nsec,
				   &a->child_attr);
		break;
	case NXFS_MK_MKNOD:
		ret = nxfs_k_mknod(sbi->core, a->dir->i_ino, a->name, a->name_len,
				   a->mode, a->rdev, a->uid, a->gid,
				   a->ts.tv_sec, a->ts.tv_nsec,
				   &a->child_attr);
		break;
	case NXFS_MK_SYMLINK:
		ret = nxfs_k_symlink(sbi->core, a->dir->i_ino, a->name,
				     a->name_len, a->target, a->target_len,
				     a->uid, a->gid,
				     a->ts.tv_sec, a->ts.tv_nsec,
				     &a->child_attr);
		break;
	default:
		return -EINVAL;
	}
	if (ret)
		return ret;
	if (a->kind != NXFS_MK_TMPFILE)
		nxfs_refresh_dir(sbi, a->dir, a->kind == NXFS_MK_DIR, &a->ts);
	a->inode_ret = nxfs_hash_made(sbi, a);
	return 0;
}

/* @file: with NXFS_MK_TMPFILE only, and @dentry is the one it has. */
static int nxfs_make_node(struct mnt_idmap *idmap, struct inode *dir,
			  struct dentry *dentry, struct file *file,
			  enum nxfs_create_kind kind, umode_t mode, dev_t rdev,
			  const char *symname)
{
	struct super_block *sb = dir->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct posix_acl *dacl = NULL, *acl = NULL;
	struct nxfs_make_args *args;
	struct inode *inode;
	kuid_t kuid;
	kgid_t kgid;
	int ret;

	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	kuid = mapped_fsuid(idmap, sb->s_user_ns);
	kgid = mapped_fsgid(idmap, sb->s_user_ns);
	if (!uid_valid(kuid) || !gid_valid(kgid))
		return -EOVERFLOW;

	args = kzalloc(sizeof(*args), GFP_KERNEL | __GFP_NOWARN);
	if (!args)
		return -ENOMEM;

	args->kind = kind;
	args->dir = dir;
	if (kind != NXFS_MK_TMPFILE) {
		args->name = (const unsigned char *)dentry->d_name.name;
		args->name_len = dentry->d_name.len;
	}
	args->rdev = (kind == NXFS_MK_MKNOD) ? (u64)new_encode_dev(rdev) : 0;
	args->uid = from_kuid(sb->s_user_ns, kuid);
	args->gid = from_kgid(sb->s_user_ns, kgid);
	if (kind == NXFS_MK_SYMLINK) {
		args->target_len = strlen(symname);
		if (!args->target_len) {
			ret = -EINVAL;
			goto out;
		}
		if (args->target_len > NXFS_K_MAX_SYMLINK) {
			ret = -ENAMETOOLONG;
			goto out;
		}
		args->target = (const unsigned char *)symname;
	}
	/*
	 * What the default ACL of @dir makes of the mode, or the umask without
	 * one: with SB_POSIXACL the VFS leaves that to the file system.
	 */
	ret = posix_acl_create(dir, &mode, &dacl, &acl);
	if (!ret && acl)
		ret = nxfs_acl_to_bytes(acl, &args->acls.access,
					&args->acls.access_len);
	if (!ret && dacl)
		ret = nxfs_acl_to_bytes(dacl, &args->acls.def,
					&args->acls.def_len);
	if (ret)
		goto out;
	args->mode = mode;
	ktime_get_coarse_real_ts64(&args->ts);

	/*
	 * First, because it can fail: once the core has made the file, the
	 * call must succeed. Or it would exist while the dentry says it does
	 * not, and every later open would get -EEXIST.
	 */
	inode = new_inode(sb);
	if (!inode) {
		ret = -ENOMEM;
		goto out;
	}
	inode->i_mode = mode;
	inode->i_uid = kuid;
	if (dir->i_mode & S_ISGID) {
		inode->i_gid = dir->i_gid;
		if (S_ISDIR(mode))
			inode->i_mode |= S_ISGID;
	} else {
		inode->i_gid = kgid;
	}
	ret = security_inode_init_security(inode, dir,
					   file ? NULL : &dentry->d_name,
					   nxfs_initxattrs, &args->xattrs);
	if (ret == -EOPNOTSUPP)
		ret = 0;
	if (ret) {
		iput(inode);
		goto out;
	}
	args->inode = inode;
	ret = nxfs_run_using_space(sbi, nxfs_do_make, args, false);
	if (ret) {
		iput(inode);
		/* It can be there: then only reading it back has failed. */
		if (ret == -EIO || ret == -EUCLEAN)
			d_drop(dentry);
		goto out;
	}
	set_cached_acl(inode, ACL_TYPE_ACCESS, acl);
	set_cached_acl(inode, ACL_TYPE_DEFAULT, dacl);
	ret = args->inode_ret;
	if (!ret && !args->hashed && insert_inode_locked(inode))
		ret = -EUCLEAN;
	if (ret) {
		iput(inode);
		d_drop(dentry);
		goto out;
	}
	if (file) {
		set_nlink(inode, 1);	/* which d_tmpfile() takes away */
		d_tmpfile(file, inode);
		unlock_new_inode(inode);
		nxfs_arm_after_mutation(sbi);
		goto out;
	}
	d_instantiate_new(dentry, inode);
	ret = nxfs_names_changed(sbi, dir, dir);
out:
	posix_acl_release(acl);
	posix_acl_release(dacl);
	nxfs_free_acl_bytes(&args->acls);
	nxfs_free_init_xattrs(&args->xattrs);
	kfree(args);
	return ret;
}

static int nxfs_create(struct mnt_idmap *idmap, struct inode *dir,
		       struct dentry *dentry, umode_t mode, bool excl)
{
	(void)excl;
	return nxfs_make_node(idmap, dir, dentry, NULL, NXFS_MK_REG,
			      S_IFREG | (mode & 07777), 0, NULL);
}

static int nxfs_tmpfile(struct mnt_idmap *idmap, struct inode *dir,
			struct file *file, umode_t mode)
{
	int ret = nxfs_make_node(idmap, dir, file->f_path.dentry, file,
				 NXFS_MK_TMPFILE, S_IFREG | (mode & 07777), 0,
				 NULL);

	return finish_open_simple(file, ret);
}

static struct dentry *nxfs_mkdir(struct mnt_idmap *idmap, struct inode *dir,
				 struct dentry *dentry, umode_t mode)
{
	int ret = nxfs_make_node(idmap, dir, dentry, NULL, NXFS_MK_DIR,
				 S_IFDIR | (mode & 07777), 0, NULL);

	return ret ? ERR_PTR(ret) : NULL;
}

static int nxfs_mknod(struct mnt_idmap *idmap, struct inode *dir,
		      struct dentry *dentry, umode_t mode, dev_t rdev)
{
	return nxfs_make_node(idmap, dir, dentry, NULL, NXFS_MK_MKNOD, mode,
			      rdev, NULL);
}

static int nxfs_symlink(struct mnt_idmap *idmap, struct inode *dir,
			struct dentry *dentry, const char *symname)
{
	return nxfs_make_node(idmap, dir, dentry, NULL, NXFS_MK_SYMLINK,
			      S_IFLNK | 0777, 0, symname);
}

struct nxfs_link_args {
	struct inode *inode;
	struct inode *dir;
	const unsigned char *name;
	size_t name_len;
	struct timespec64 ts;
	struct nxfs_k_attr attr;
};

static int nxfs_do_link(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_link_args *a = opaque;
	int ret;

	/* (The VFS lets no deleted file through, only one of nxfs_tmpfile().) */
	ret = nxfs_k_link(sbi->core, a->inode->i_ino, a->dir->i_ino, a->name,
			  a->name_len, !a->inode->i_nlink, a->ts.tv_sec,
			  a->ts.tv_nsec, &a->attr);
	if (ret)
		return ret;
	set_nlink(a->inode, a->attr.nlink);
	nxfs_touch_ctime(a->inode, &a->ts);
	nxfs_refresh_dir(sbi, a->dir, 0, &a->ts);
	return 0;
}

static int nxfs_link(struct dentry *old_dentry, struct inode *dir,
		     struct dentry *new_dentry)
{
	struct super_block *sb = dir->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct inode *inode = d_inode(old_dentry);
	bool unnamed = !inode->i_nlink;
	struct nxfs_link_args *args;
	int ret;

	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	args = kzalloc(sizeof(*args), GFP_KERNEL | __GFP_NOWARN);
	if (!args)
		return -ENOMEM;

	args->inode = inode;
	args->dir = dir;
	args->name = (const unsigned char *)new_dentry->d_name.name;
	args->name_len = new_dentry->d_name.len;
	ktime_get_coarse_real_ts64(&args->ts);

	ret = nxfs_run_using_space(sbi, nxfs_do_link, args, false);
	if (ret) {
		if (ret == -EIO || ret == -EUCLEAN)
			d_drop(new_dentry); /* as in nxfs_make_node() */
		goto out;
	}

	/* Its times were not worth writing before (nxfs_write_inode()). */
	if (unnamed)
		mark_inode_dirty(inode);
	ihold(inode);
	d_instantiate(new_dentry, inode);
	ret = nxfs_names_changed(sbi, dir, dir);
out:
	kfree(args);
	return ret;
}

struct nxfs_remove_args {
	bool is_dir;
	struct inode *dir;
	struct inode *victim;
	const unsigned char *name;
	size_t name_len;
	struct timespec64 ts;
};

/*
 * The core keeps the data of a deleted file while it is pinned. Pin @inode
 * before its name goes, if it is not pinned yet.
 */
static int nxfs_pin(struct nxfs_sb_info *sbi, struct inode *inode, bool *did)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);
	bool pinned;
	int ret;

	spin_lock(&ni->lock);
	pinned = ni->pinned_open;
	spin_unlock(&ni->lock);
	*did = false;
	if (pinned)
		return 0;
	ret = nxfs_k_open_pin(sbi->core, inode->i_ino);
	*did = !ret;
	/*
	 * What is in it is of a later version of the format. It can be deleted,
	 * and as nobody can read or change it, nothing has to be kept for them.
	 */
	return ret == -EOPNOTSUPP ? 0 : ret;
}

/* Keep the new pin if the file is gone, until nxfs_evict_inode(). */
static void nxfs_settle_pin(struct nxfs_sb_info *sbi, struct inode *inode,
			    bool gone, const struct timespec64 *ts)
{
	struct nxfs_inode_info *ni = nxfs_i(inode);

	if (!gone) {
		nxfs_k_release_pin(sbi->core, inode->i_ino, ts->tv_sec,
				   ts->tv_nsec);
		return;
	}
	spin_lock(&ni->lock);
	ni->pinned_open = true;
	spin_unlock(&ni->lock);
}

/* @inode lost a name. */
static void nxfs_lost_name(struct inode *inode, const struct timespec64 *ts)
{
	if (S_ISDIR(inode->i_mode))
		clear_nlink(inode);
	else
		drop_nlink(inode);
	nxfs_touch_ctime(inode, ts);
}

static int nxfs_do_remove(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_remove_args *a = opaque;
	bool did_pin;
	int ret;

	ret = nxfs_pin(sbi, a->victim, &did_pin);
	if (ret)
		return ret;
	if (a->is_dir)
		ret = nxfs_k_rmdir(sbi->core, a->dir->i_ino, a->name,
				   a->name_len, a->ts.tv_sec, a->ts.tv_nsec);
	else
		ret = nxfs_k_unlink(sbi->core, a->dir->i_ino, a->name,
				    a->name_len, a->ts.tv_sec, a->ts.tv_nsec);
	if (!ret) {
		nxfs_lost_name(a->victim, &a->ts);
		nxfs_refresh_dir(sbi, a->dir, -a->is_dir, &a->ts);
	}
	if (did_pin)
		nxfs_settle_pin(sbi, a->victim, !ret && !a->victim->i_nlink,
				&a->ts);
	return ret;
}

static int nxfs_remove(struct inode *dir, struct dentry *dentry, bool is_dir)
{
	struct super_block *sb = dir->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct inode *victim = d_inode(dentry);
	struct nxfs_remove_args *args;
	int ret;

	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	args = kzalloc(sizeof(*args), GFP_KERNEL | __GFP_NOWARN);
	if (!args)
		return -ENOMEM;

	args->is_dir = is_dir;
	args->dir = dir;
	args->victim = victim;
	args->name = (const unsigned char *)dentry->d_name.name;
	args->name_len = dentry->d_name.len;
	ktime_get_coarse_real_ts64(&args->ts);

	/* Deleting may also take space first: write accepted pages before. */
	ret = nxfs_run_using_space(sbi, nxfs_do_remove, args, true);
	if (ret)
		goto out;
	ret = nxfs_names_changed(sbi, dir, dir);
out:
	kfree(args);
	return ret;
}

static int nxfs_unlink(struct inode *dir, struct dentry *dentry)
{
	return nxfs_remove(dir, dentry, false);
}

static int nxfs_rmdir(struct inode *dir, struct dentry *dentry)
{
	return nxfs_remove(dir, dentry, true);
}

struct nxfs_rename_args {
	struct inode *old_dir;
	struct inode *new_dir;
	struct inode *old_inode;
	struct inode *new_inode;
	const unsigned char *old_name;
	size_t old_len;
	const unsigned char *new_name;
	size_t new_len;
	u32 kflags;
	u32 uid;	/* of a whiteout */
	u32 gid;
	struct nxfs_init_xattrs xattrs;
	struct timespec64 ts;
};

static int nxfs_do_rename(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_rename_args *a = opaque;
	struct inode *old = a->old_inode, *new = a->new_inode;
	bool exchange = a->kflags & NXFS_K_RENAME_EXCHANGE;
	struct inode *victim = !exchange && new != old ? new : NULL;
	int old_diff = 0, new_diff = 0;
	bool did_pin = false;
	int ret;

	if (victim) {
		ret = nxfs_pin(sbi, victim, &did_pin);
		if (ret)
			return ret;
	}
	ret = nxfs_pass_xattrs(sbi, &a->xattrs);
	if (!ret)
		ret = nxfs_k_rename(sbi->core,
				    a->old_dir->i_ino, a->old_name, a->old_len,
				    a->new_dir->i_ino, a->new_name, a->new_len,
				    a->kflags, a->uid, a->gid, a->ts.tv_sec,
				    a->ts.tv_nsec);
	if (!ret) {
		nxfs_touch_ctime(old, &a->ts);
		if (victim)
			nxfs_lost_name(victim, &a->ts);
		else if (new && new != old)
			nxfs_touch_ctime(new, &a->ts);
		/* Link counts of the parents, if the core cannot tell them. */
		if (S_ISDIR(old->i_mode)) {
			old_diff--;
			new_diff++;
		}
		if (new && S_ISDIR(new->i_mode)) {
			new_diff--;
			old_diff += exchange;
		}
		if (a->new_dir == a->old_dir)
			old_diff += new_diff;
		else
			nxfs_refresh_dir(sbi, a->new_dir, new_diff, &a->ts);
		nxfs_refresh_dir(sbi, a->old_dir, old_diff, &a->ts);
	}
	if (did_pin)
		nxfs_settle_pin(sbi, victim, !ret && !victim->i_nlink, &a->ts);
	return ret;
}

/* The owner and the security label of what a rename leaves in @dir. */
static int nxfs_prepare_whiteout(struct mnt_idmap *idmap, struct inode *dir,
				 struct dentry *dentry,
				 struct nxfs_rename_args *args)
{
	struct super_block *sb = dir->i_sb;
	kuid_t kuid = mapped_fsuid(idmap, sb->s_user_ns);
	kgid_t kgid = mapped_fsgid(idmap, sb->s_user_ns);
	struct inode *inode;
	int ret;

	if (!uid_valid(kuid) || !gid_valid(kgid))
		return -EOVERFLOW;
	args->uid = from_kuid(sb->s_user_ns, kuid);
	args->gid = from_kgid(sb->s_user_ns, kgid);
	/* Only to ask with: a later lookup reads the real one. */
	inode = new_inode(sb);
	if (!inode)
		return -ENOMEM;
	inode->i_mode = S_IFCHR | WHITEOUT_MODE;
	inode->i_uid = kuid;
	inode->i_gid = dir->i_mode & S_ISGID ? dir->i_gid : kgid;
	ret = security_inode_init_security(inode, dir, &dentry->d_name,
					   nxfs_initxattrs, &args->xattrs);
	iput(inode);
	return ret == -EOPNOTSUPP ? 0 : ret;
}

static int nxfs_rename(struct mnt_idmap *idmap, struct inode *old_dir,
		       struct dentry *old_dentry, struct inode *new_dir,
		       struct dentry *new_dentry, unsigned int flags)
{
	struct super_block *sb = old_dir->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct inode *old_inode = d_inode(old_dentry);
	struct inode *new_inode = d_inode(new_dentry);
	struct nxfs_rename_args *args;
	u32 kflags = 0;
	int ret;

	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	if (flags & ~(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT))
		return -EINVAL;
	if ((flags & RENAME_EXCHANGE) && flags != RENAME_EXCHANGE)
		return -EINVAL;
	if (flags & RENAME_NOREPLACE)
		kflags |= NXFS_K_RENAME_NOREPLACE;
	if (flags & RENAME_EXCHANGE)
		kflags |= NXFS_K_RENAME_EXCHANGE;
	if (flags & RENAME_WHITEOUT)
		kflags |= NXFS_K_RENAME_WHITEOUT;

	args = kzalloc(sizeof(*args), GFP_KERNEL | __GFP_NOWARN);
	if (!args)
		return -ENOMEM;

	args->old_dir = old_dir;
	args->new_dir = new_dir;
	args->old_inode = old_inode;
	args->new_inode = new_inode;
	args->old_name = (const unsigned char *)old_dentry->d_name.name;
	args->old_len = old_dentry->d_name.len;
	args->new_name = (const unsigned char *)new_dentry->d_name.name;
	args->new_len = new_dentry->d_name.len;
	args->kflags = kflags;
	ktime_get_coarse_real_ts64(&args->ts);

	/*
	 * Saving by rename: give the core the new file's data before it takes
	 * the old file's name, so that a crash leaves one or the other, never
	 * an empty file, also when the program did not call fsync. If that data
	 * is lost, now or in an earlier writeback nobody heard of, the old file
	 * stays: it is the only good copy. The error is kept for fsync.
	 */
	if (new_inode && !(flags & RENAME_EXCHANGE) &&
	    S_ISREG(old_inode->i_mode)) {
		int lost;

		ret = filemap_fdatawrite(old_inode->i_mapping);
		lost = filemap_fdatawait_keep_errors(old_inode->i_mapping);
		if (!ret)
			ret = lost;
		if (ret)
			goto out;
	}

	if (flags & RENAME_WHITEOUT) {
		ret = nxfs_prepare_whiteout(idmap, old_dir, old_dentry, args);
		if (ret)
			goto out;
	}
	ret = nxfs_run_using_space(sbi, nxfs_do_rename, args, false);
	if (ret)
		goto out;
	ret = nxfs_names_changed(sbi, old_dir, new_dir);
out:
	nxfs_free_init_xattrs(&args->xattrs);
	kfree(args);
	return ret;
}

struct nxfs_setattr_args {
	struct inode *inode;
	const struct iattr *iattr;
	struct nxfs_k_setattr req;
	struct nxfs_acl_bytes acls;	/* not with a new size */
	struct timespec64 ts;
	struct nxfs_k_attr out;
};

static int nxfs_do_setattr(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_setattr_args *a = opaque;
	struct inode *inode = a->inode;
	struct nxfs_k_setattr *r = &a->req;
	u32 given = r->valid;
	int ret;

	/* Times that do not change now: the inode's, which may be newer. */
	nxfs_set_times(r, inode);
	if (a->iattr->ia_valid & ATTR_ATIME) {
		r->atime_sec = a->iattr->ia_atime.tv_sec;
		r->atime_nsec = a->iattr->ia_atime.tv_nsec;
	}
	if (a->iattr->ia_valid & ATTR_MTIME) {
		r->mtime_sec = a->iattr->ia_mtime.tv_sec;
		r->mtime_nsec = a->iattr->ia_mtime.tv_nsec;
	} else if ((given & NXFS_K_ATTR_SIZE) &&
		   r->size != i_size_read(inode)) {
		r->mtime_sec = a->ts.tv_sec;
		r->mtime_nsec = a->ts.tv_nsec;
		r->ctime_sec = a->ts.tv_sec;
		r->ctime_nsec = a->ts.tv_nsec;
	}
	if (a->iattr->ia_valid & ATTR_CTIME) {
		r->ctime_sec = a->iattr->ia_ctime.tv_sec;
		r->ctime_nsec = a->iattr->ia_ctime.tv_nsec;
	}
	ret = nxfs_pass_acls(sbi, &a->acls);
	if (!ret)
		ret = nxfs_k_setattr(sbi->core, inode->i_ino, r,
				     a->ts.tv_sec, a->ts.tv_nsec, &a->out);
	r->valid = given;	/* the caller may try again */
	if (ret)
		return ret;

	inode->i_mode = a->out.mode;
	i_uid_write(inode, a->out.uid);
	i_gid_write(inode, a->out.gid);
	inode_set_atime(inode, a->out.atime_sec, a->out.atime_nsec);
	nxfs_apply_mctime(inode, &a->out);
	if (inode->i_mode & (S_ISUID | S_ISGID))
		inode->i_flags &= ~S_NOSEC;
	if (S_ISREG(inode->i_mode)) {
		nxfs_i(inode)->core_size = a->out.size;
		nxfs_apply_blocks(inode, &a->out);
	}
	nxfs_bump_iversion(inode);
	return 0;
}

/*
 * Change the size. The core goes first: if it fails, the page cache still has
 * everything. Nothing can use the old state in between: the caller holds
 * i_rwsem (writes), invalidate_lock stops reads into the page cache and
 * wb_sem stops writeback, which could bring back data past the new end.
 */
static int nxfs_resize(struct inode *inode, struct nxfs_setattr_args *args)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_inode_info *ni = nxfs_i(inode);
	struct address_space *mapping = inode->i_mapping;
	loff_t size = args->iattr->ia_size;
	bool retried = false;
	int ret;

	ret = nxfs_data_before_size(inode, size);
	if (ret)
		return ret;
again:
	/* Making room writes pages back: not with the locks below. */
	ret = nxfs_reserve_call(sbi, size <= i_size_read(inode));
	if (ret)
		return ret;
	filemap_invalidate_lock(mapping);
	down_write(&ni->wb_sem);
	ret = nxfs_run_reserved(sbi, nxfs_do_setattr, args);
	if (!ret) {
		loff_t old = i_size_read(inode);

		if (!size && old)
			WRITE_ONCE(ni->flush_on_close, true);
		if (size > old)
			nxfs_close_last_folio(inode, old);
		truncate_setsize(inode, size);
	}
	up_write(&ni->wb_sem);
	filemap_invalidate_unlock(mapping);
	if (ret == -ENOSPC && !retried) {
		retried = true;
		nxfs_make_room(sbi, inode, true, NXFS_CALL_CHARGE);
		goto again;
	}
	/* A truncate frees many extents later, step by step. */
	if (!ret && READ_ONCE(ni->blocks_shrinking))
		nxfs_arm_commit_work(sbi, HZ / 4);
	return ret;
}

static int nxfs_setattr(struct mnt_idmap *idmap, struct dentry *dentry,
			struct iattr *iattr)
{
	struct inode *inode = d_inode(dentry);
	struct super_block *sb = inode->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_setattr_args *args;
	struct posix_acl *acl = NULL;
	int ret;

	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	/*
	 * The VFS lets ftruncate(2) through, of a file that was open before,
	 * and chown(2) that changes nothing. It has refused all that S_APPEND
	 * forbids. (ATTR_MODE can still be there: a write to such a file takes
	 * its setuid bit away.)
	 */
	if (IS_IMMUTABLE(inode))
		return -EPERM;
	ret = setattr_prepare(idmap, dentry, iattr);
	if (ret)
		return ret;
	if ((iattr->ia_valid & ATTR_SIZE) && !S_ISREG(inode->i_mode))
		return -EINVAL;

	args = kzalloc(sizeof(*args), GFP_KERNEL | __GFP_NOWARN);
	if (!args)
		return -ENOMEM;

	args->inode = inode;
	args->iattr = iattr;
	/* One time for all that changes, also for an ACL that follows. */
	if (iattr->ia_valid & ATTR_CTIME)
		args->ts = iattr->ia_ctime;
	else
		ktime_get_coarse_real_ts64(&args->ts);

	if (iattr->ia_valid & ATTR_MODE) {
		args->req.valid |= NXFS_K_ATTR_MODE;
		args->req.mode = iattr->ia_mode;
	}
	if (iattr->ia_valid & ATTR_UID) {
		kuid_t kuid = from_vfsuid(idmap, sb->s_user_ns,
					  iattr->ia_vfsuid);
		if (!uid_valid(kuid)) {
			ret = -EOVERFLOW;
			goto out;
		}
		args->req.valid |= NXFS_K_ATTR_UID;
		args->req.uid = from_kuid(sb->s_user_ns, kuid);
	}
	if (iattr->ia_valid & ATTR_GID) {
		kgid_t kgid = from_vfsgid(idmap, sb->s_user_ns,
					  iattr->ia_vfsgid);
		if (!gid_valid(kgid)) {
			ret = -EOVERFLOW;
			goto out;
		}
		args->req.valid |= NXFS_K_ATTR_GID;
		args->req.gid = from_kgid(sb->s_user_ns, kgid);
	}
	if (iattr->ia_valid & ATTR_SIZE) {
		args->req.valid |= NXFS_K_ATTR_SIZE;
		args->req.size = iattr->ia_size;
		/* A mode that comes with it only loses set-id bits. */
		ret = nxfs_resize(inode, args);
	} else {
		/* The ACL follows the mode: it could grant more otherwise. */
		if ((iattr->ia_valid & ATTR_MODE) && !S_ISLNK(inode->i_mode))
			acl = get_inode_acl(inode, ACL_TYPE_ACCESS);
		if (IS_ERR(acl)) {
			ret = PTR_ERR(acl);
			acl = NULL;
			goto out;
		}
		if (acl) {
			ret = __posix_acl_chmod(&acl, GFP_KERNEL,
						iattr->ia_mode);
			if (!ret)
				ret = nxfs_acl_to_bytes(acl, &args->acls.access,
							&args->acls.access_len);
			if (ret)
				goto out;
		}
		ret = nxfs_run_using_space(sbi, nxfs_do_setattr, args, false);
		if (!ret && acl)
			set_cached_acl(inode, ACL_TYPE_ACCESS, acl);
	}
	if (!ret)
		nxfs_arm_after_mutation(sbi);
out:
	posix_acl_release(acl);
	nxfs_free_acl_bytes(&args->acls);
	kfree(args);
	return ret;
}

/* The mode that an access ACL gives changes in the same transaction. */
static int nxfs_set_acl(struct mnt_idmap *idmap, struct dentry *dentry,
			struct posix_acl *acl, int type)
{
	struct inode *inode = d_inode(dentry);
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct iattr iattr = { .ia_valid = ATTR_CTIME };
	struct nxfs_setattr_args *args;
	umode_t mode = inode->i_mode;
	int ret;

	ret = nxfs_check_writable(inode->i_sb);
	if (ret)
		return ret;
	if (type == ACL_TYPE_DEFAULT && !S_ISDIR(mode))
		return acl ? -EACCES : 0;
	args = kzalloc(sizeof(*args), GFP_KERNEL | __GFP_NOWARN);
	if (!args)
		return -ENOMEM;
	args->inode = inode;
	args->iattr = &iattr;
	ktime_get_coarse_real_ts64(&args->ts);
	iattr.ia_ctime = args->ts;
	if (type == ACL_TYPE_DEFAULT) {
		args->acls.def = "";
		if (acl)
			ret = nxfs_acl_to_bytes(acl, &args->acls.def,
						&args->acls.def_len);
	} else {
		/* One that says no more than the mode is not stored. */
		if (acl)
			ret = posix_acl_update_mode(idmap, inode, &mode, &acl);
		if (ret)
			goto out;
		args->req.valid = NXFS_K_ATTR_MODE;
		args->req.mode = mode;
		args->acls.access = "";
		if (acl)
			ret = nxfs_acl_to_bytes(acl, &args->acls.access,
						&args->acls.access_len);
	}
	if (ret)
		goto out;
	ret = nxfs_run_using_space(sbi, nxfs_do_setattr, args, false);
	if (!ret) {
		set_cached_acl(inode, type, acl);
		nxfs_arm_after_mutation(sbi);
	}
out:
	nxfs_free_acl_bytes(&args->acls);
	kfree(args);
	return ret;
}

static int nxfs_fsync(struct file *file, loff_t start, loff_t end,
		      int datasync)
{
	struct inode *inode = file->f_mapping->host;
	struct super_block *sb = inode->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_fsync_args args;
	int ret, err;

	/* After an abort, every fsync on every file returns -EIO. */
	if (nxfs_is_over(sbi))
		return -EIO;
	/* Nothing to write, but data may have been lost before the remount. */
	if (sb_rdonly(sb))
		return file_check_and_advance_wb_err(file);

	/* The size goes with the data, and a truncate goes to the core at once. */
	ret = file_write_and_wait_range(file, start, end);
	if (!ret && (!datasync ||
		     (inode_state_read_once(inode) & I_DIRTY_DATASYNC)))
		ret = sync_inode_metadata(inode, 1);
	if (!ret) {
		args.ino = inode->i_ino;
		ktime_get_coarse_real_ts64(&args.ts);
		ret = nxfs_run_changing(sbi, nxfs_do_fsync, &args);
	}
	/* Also what write_inode recorded: it must not come a second time. */
	err = file_check_and_advance_wb_err(file);
	if (nxfs_is_over(sbi))
		return -EIO;
	return ret ? ret : err;
}

/*
 * chattr and lsattr know three attributes: "c", compress what is written, "i",
 * cannot be changed, and "a", can only grow.
 */
static const struct {
	u32 fl;
	u64 core;
} nxfs_flags[] = {
	{ FS_COMPR_FL, NXFS_K_INODE_COMPRESS },
	{ FS_IMMUTABLE_FL, NXFS_K_INODE_IMMUTABLE },
	{ FS_APPEND_FL, NXFS_K_INODE_APPEND },
};

static int nxfs_fileattr_get(struct dentry *dentry, struct file_kattr *fa)
{
	struct nxfs_inode_info *ni = nxfs_i(d_inode(dentry));
	u32 flags = 0;
	int i;

	for (i = 0; i < ARRAY_SIZE(nxfs_flags); i++)
		if (ni->flags & nxfs_flags[i].core)
			flags |= nxfs_flags[i].fl;
	fileattr_fill_flags(fa, flags);
	return 0;
}

struct nxfs_flags_args {
	struct inode *inode;
	u64 set;
	u64 clear;
	struct timespec64 ts;
	struct nxfs_k_attr out;
};

static int nxfs_do_set_flags(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_flags_args *a = opaque;
	int ret;

	/* (Taken here: a store into a mapping can set a later time meanwhile.) */
	ktime_get_coarse_real_ts64(&a->ts);
	ret = nxfs_k_set_flags(sbi->core, a->inode->i_ino, a->set, a->clear,
			       a->ts.tv_sec, a->ts.tv_nsec, &a->out);
	if (ret)
		return ret;
	nxfs_apply_flags(a->inode, a->out.flags);
	/* (The mtime of the core can be older than that of the inode.) */
	inode_set_ctime(a->inode, a->out.ctime_sec, a->out.ctime_nsec);
	nxfs_bump_iversion(a->inode);
	return 0;
}

static int nxfs_fileattr_set(struct mnt_idmap *idmap, struct dentry *dentry,
			     struct file_kattr *fa)
{
	struct inode *inode = d_inode(dentry);
	struct nxfs_sb_info *sbi = nxfs_sbi(inode->i_sb);
	struct nxfs_flags_args args = { .inode = inode };
	u64 old = nxfs_i(inode)->flags;
	u32 left = fa->flags;
	int i, ret;

	if (fileattr_has_fsx(fa))
		return -EOPNOTSUPP;
	for (i = 0; i < ARRAY_SIZE(nxfs_flags); i++) {
		bool on = fa->flags & nxfs_flags[i].fl;

		left &= ~nxfs_flags[i].fl;
		/* (FS_IOC_FSSETXATTR does not say anything about this one.) */
		if (!fa->flags_valid && nxfs_flags[i].fl == FS_COMPR_FL)
			continue;
		if (on && !(old & nxfs_flags[i].core))
			args.set |= nxfs_flags[i].core;
		if (!on && (old & nxfs_flags[i].core))
			args.clear |= nxfs_flags[i].core;
	}
	if (left)
		return -EOPNOTSUPP;
	if (!args.set && !args.clear)
		return 0;
	/* A directory does not hand "c" on to new files. */
	if (!S_ISREG(inode->i_mode) &&
	    (!S_ISDIR(inode->i_mode) ||
	     ((args.set | args.clear) & NXFS_K_INODE_COMPRESS)))
		return -EOPNOTSUPP;
	ret = nxfs_check_writable(inode->i_sb);
	if (ret)
		return ret;
	/* What was written before goes to the volume, or the caller is told. */
	if ((args.set & NXFS_K_INODE_IMMUTABLE) && S_ISREG(inode->i_mode)) {
		ret = filemap_write_and_wait(inode->i_mapping);
		if (ret)
			return ret;
	}
	/* Taking a protection away can be the first step to free space. */
	ret = nxfs_run_using_space(sbi, nxfs_do_set_flags, &args, !args.set);
	if (ret)
		return ret;
	nxfs_arm_after_mutation(sbi);
	/*
	 * A mapping can have stored something meanwhile. Wait for the faults
	 * that have not seen the flag, and write it back: that makes the pages
	 * read-only, and the next store fails. (fsync() reports an error.)
	 */
	if ((args.set & NXFS_K_INODE_IMMUTABLE) && S_ISREG(inode->i_mode)) {
		filemap_invalidate_lock(inode->i_mapping);
		filemap_invalidate_unlock(inode->i_mapping);
		nxfs_flush_inode(inode);
	}
	return 0;
}

static const struct inode_operations nxfs_dir_iops = {
	.lookup = nxfs_lookup,
	.getattr = nxfs_getattr,
	.listxattr = nxfs_listxattr,
	.get_inode_acl = nxfs_get_inode_acl,
	.get_acl = nxfs_get_acl,
	.set_acl = nxfs_set_acl,
	.create = nxfs_create,
	.link = nxfs_link,
	.unlink = nxfs_unlink,
	.symlink = nxfs_symlink,
	.mkdir = nxfs_mkdir,
	.rmdir = nxfs_rmdir,
	.mknod = nxfs_mknod,
	.rename = nxfs_rename,
	.setattr = nxfs_setattr,
	.fileattr_get = nxfs_fileattr_get,
	.fileattr_set = nxfs_fileattr_set,
	.tmpfile = nxfs_tmpfile,
};

/* The first run behind @off, with those that go on with it on the device. */
static int nxfs_whole_run(struct nxfs_sb_info *sbi, u64 ino, u64 off,
			  struct nxfs_k_run *run)
{
	struct nxfs_k_run next;
	int ret;

	nxfs_lock(sbi);
	ret = nxfs_k_next_run(sbi->core, ino, off, run);
	/* (In small portions: the lock is that of the whole mount.) */
	for (unsigned int i = 0; ret == 1 && i < 64; i++) {
		if (run->flags & (FIEMAP_EXTENT_ENCODED |
				  FIEMAP_EXTENT_DATA_INLINE) ||
		    nxfs_k_next_run(sbi->core, ino, run->start + run->len,
				    &next) != 1 ||
		    next.flags != run->flags ||
		    next.start != run->start + run->len ||
		    next.device != run->device + run->len)
			break;
		run->len += next.len;
	}
	nxfs_unlock(sbi);
	return ret;
}

static int nxfs_fiemap(struct inode *inode, struct fiemap_extent_info *info,
		       u64 start, u64 len)
{
	struct super_block *sb = inode->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_k_run run, next = {};
	struct nxfs_time_args args;
	int ret, more;

	ret = fiemap_prep(inode, info, start, &len, 0);
	if (ret)
		return ret;
	/* Pages that are not written have no place yet: write them always. */
	ret = filemap_write_and_wait(inode->i_mapping);
	if (ret)
		return ret;
	/* What is shared is known after a commit. */
	if (!nxfs_check_writable(sb)) {
		ktime_get_coarse_real_ts64(&args.ts);
		ret = nxfs_run_changing(sbi, nxfs_do_commit_batch, &args);
		if (ret)
			return ret;
	}
	more = nxfs_whole_run(sbi, inode->i_ino, start, &run);
	while (more == 1 && run.start < start + len) {
		if (fatal_signal_pending(current))
			return -EINTR;
		more = nxfs_whole_run(sbi, inode->i_ino, run.start + run.len,
				      &next);
		if (more < 0)
			return more;
		if (more == 1 && next.start < run.start + run.len) {
			/* The file has changed between: go on where this run ends. */
			u64 seen = run.start + run.len - next.start;

			if (seen >= next.len)
				return -EIO;
			next.start += seen;
			next.len -= seen;
			if (!(next.flags & (FIEMAP_EXTENT_ENCODED |
					    FIEMAP_EXTENT_DATA_INLINE)))
				next.device += seen;
		}
		ret = fiemap_fill_next_extent(info, run.start, run.device,
					      run.len, run.flags |
					      (more ? 0 : FIEMAP_EXTENT_LAST));
		if (ret)
			return ret < 0 ? ret : 0; /* 1: there is no more room */
		run = next;
		cond_resched();
	}
	return more < 0 ? more : 0;
}

static const struct inode_operations nxfs_file_iops = {
	.fiemap = nxfs_fiemap,
	.fileattr_get = nxfs_fileattr_get,
	.fileattr_set = nxfs_fileattr_set,
	.getattr = nxfs_getattr,
	.listxattr = nxfs_listxattr,
	.get_inode_acl = nxfs_get_inode_acl,
	.get_acl = nxfs_get_acl,
	.set_acl = nxfs_set_acl,
	.setattr = nxfs_setattr,
};

static const struct inode_operations nxfs_symlink_iops = {
	.get_link = nxfs_get_link,
	.getattr = nxfs_getattr,
	.listxattr = nxfs_listxattr,
	.get_inode_acl = nxfs_get_inode_acl,
	.get_acl = nxfs_get_acl,
	.setattr = nxfs_setattr,
};

static const struct inode_operations nxfs_special_iops = {
	.getattr = nxfs_getattr,
	.listxattr = nxfs_listxattr,
	.get_inode_acl = nxfs_get_inode_acl,
	.get_acl = nxfs_get_acl,
	.set_acl = nxfs_set_acl,
	.setattr = nxfs_setattr,
};

/* EXT4_IOC_SHUTDOWN, XFS_IOC_GOINGDOWN: <linux/fs.h> has no name for it. */
#define NXFS_IOC_SHUTDOWN _IOR('X', 125, __u32)

enum {
	NXFS_SHUTDOWN_SYNC = 0,		/* write all that has changed first */
	NXFS_SHUTDOWN_COMMIT = 1,	/* commit the calls, without the pages */
	NXFS_SHUTDOWN_NOW = 2,		/* like a loss of power */
};

struct nxfs_shutdown_args {
	bool commit;
	struct timespec64 ts;
};

static int nxfs_do_shutdown(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_shutdown_args *a = opaque;
	int ret;

	if (atomic_read(&sbi->aborted))
		return 0;
	if (!a->commit)
		nxfs_io_drop(&sbi->io);
	ret = nxfs_k_shut_down(sbi->core, a->commit, a->ts.tv_sec,
			       a->ts.tv_nsec);
	nxfs_abort_sb(sbi, ret, ret ? "a shutdown" : NULL);
	return ret;
}

/*
 * For tests, and for a volume that must not be written to any more: the mount
 * is as after a failed commit. Without NXFS_SHUTDOWN_NOW nothing is lost that
 * the caller could count on.
 */
static int nxfs_shutdown(struct super_block *sb, u32 how)
{
	struct nxfs_shutdown_args args = { .commit = how != NXFS_SHUTDOWN_NOW };
	int ret;

	if (how > NXFS_SHUTDOWN_NOW)
		return -EINVAL;
	if (sb_rdonly(sb) || atomic_read(&nxfs_sbi(sb)->aborted))
		return 0;
	if (how == NXFS_SHUTDOWN_SYNC) {
		ret = bdev_freeze(sb->s_bdev);
		if (ret)
			return ret;
	}
	ktime_get_coarse_real_ts64(&args.ts);
	ret = nxfs_run_changing(nxfs_sbi(sb), nxfs_do_shutdown, &args);
	if (how == NXFS_SHUTDOWN_SYNC)
		bdev_thaw(sb->s_bdev);
	return ret;
}

static void nxfs_destroy_queues(struct nxfs_sb_info *sbi)
{
	if (sbi->wq)
		destroy_workqueue(sbi->wq);
	if (sbi->call_wq)
		destroy_workqueue(sbi->call_wq);
	if (sbi->stack_wq)
		destroy_workqueue(sbi->stack_wq);
	sbi->wq = NULL;
	sbi->call_wq = NULL;
	sbi->stack_wq = NULL;
}

static void nxfs_gone_work_fn(struct work_struct *work)
{
	struct nxfs_sb_info *sbi = container_of(work, struct nxfs_sb_info,
						gone_work);
	struct nxfs_shutdown_args args = { .commit = false };

	if (!READ_ONCE(sbi->writable))
		return;
	ktime_get_coarse_real_ts64(&args.ts);
	nxfs_run_here(sbi, nxfs_do_shutdown, &args, 0, 0);
}

/*
 * The device is gone, for example unplugged: nothing more can reach it. This
 * must not wait for sbi->lock: who holds it may be waiting for I/O that only
 * ends when the driver, which has called this, goes on.
 */
static void nxfs_device_gone(struct super_block *sb)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);

	WRITE_ONCE(sbi->gone, true);
	pr_err("nxfs (%s): the device is gone\n", sb->s_id);
	queue_work(sbi->wq, &sbi->gone_work);
}

struct nxfs_trim_args {
	u64 from, to, min;
	u64 blocks;		/* of this step */
};

static int nxfs_do_trim(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_trim_args *a = opaque;

	return nxfs_k_trim(sbi->core, a->from, a->to, a->min, &a->from,
			   &a->blocks);
}

/*
 * Tell the device about all free blocks, for fstrim(8). In steps, so that other
 * calls and a freeze can get in between.
 */
static int nxfs_trim(struct super_block *sb, struct fstrim_range __user *arg)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_trim_args a;
	struct fstrim_range r;
	struct nxfs_k_statfs stat;
	u64 size, done = 0;
	int ret;

	ret = nxfs_check_writable(sb);
	if (ret)
		return ret;
	if (!bdev_max_discard_sectors(sb->s_bdev))
		return -EOPNOTSUPP;
	if (copy_from_user(&r, arg, sizeof(r)))
		return -EFAULT;
	nxfs_lock(sbi);
	ret = nxfs_k_statfs(sbi->core, &stat);
	nxfs_unlock(sbi);
	if (ret)
		return ret;
	size = stat.end_block * NXFS_K_BLOCK_SIZE;
	r.minlen = max_t(u64, r.minlen, bdev_discard_granularity(sb->s_bdev));
	if (r.start >= size || r.len < NXFS_K_BLOCK_SIZE ||
	    r.minlen > NXFS_TRIM_MAX_MINLEN)
		return -EINVAL;
	r.len = min(r.len, size - r.start);
	a.from = DIV_ROUND_UP_ULL(r.start, NXFS_K_BLOCK_SIZE);
	a.to = div_u64(r.start + r.len, NXFS_K_BLOCK_SIZE);
	a.min = DIV_ROUND_UP_ULL(r.minlen, NXFS_K_BLOCK_SIZE);
	while (a.from < a.to) {
		sb_start_write(sb);
		ret = nxfs_check_writable(sb);
		if (!ret)
			ret = nxfs_run_changing(sbi, nxfs_do_trim, &a);
		sb_end_write(sb);
		if (ret)
			return ret;
		done += a.blocks;
		if (fatal_signal_pending(current))
			return -EINTR;
		cond_resched();
	}
	r.len = done * NXFS_K_BLOCK_SIZE;
	return copy_to_user(arg, &r, sizeof(r)) ? -EFAULT : 0;
}

/*
 * More blocks than a snapshot can need: it copies some hundred leaves of the
 * extent tree and the nodes above them (Cost::SNAPSHOT in the engine).
 */
#define NXFS_SNAPSHOT_ROOM	2048

struct nxfs_snapshot_args {
	struct nxfs_ioc_snapshot *req;
	struct timespec64 ts;
};

static int nxfs_do_snapshot(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_snapshot_args *a = opaque;

	return nxfs_k_snapshot(sbi->core, a->req->name, a->req->name_len,
			       a->req->flags & NXFS_IOC_READ_ONLY,
			       a->ts.tv_sec, a->ts.tv_nsec, &a->req->id);
}

/*
 * Snapshot of the mounted subvolume, with all that was written before. The
 * volume is frozen for it. So no page is dirty, and none becomes so: it could
 * count on blocks that are reserved for its file only until the snapshot is
 * there (nxfs_write_reserved()), or have less space promised than it needs.
 */
static int nxfs_snapshot(struct super_block *sb, struct nxfs_ioc_snapshot *req)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_snapshot_args args = { .req = req };
	errseq_t since;
	int ret, err, round;

	if (mutex_lock_interruptible(&sbi->snapshot_lock))
		return -EINTR;
	since = errseq_sample(&sb->s_wb_err);
	for (round = 0;; round++) {
		/* Most of it while the others go on. */
		nxfs_flush_all(sb);
		ret = freeze_super(sb, FREEZE_HOLDER_KERNEL, NULL);
		if (ret)
			break;
		ret = nxfs_check_writable(sb);
		/*
		 * Data was lost, now or before, and nobody has asked for the
		 * error with syncfs() or here: say it once. (-ENOSPC would be
		 * taken for that of the snapshot.)
		 */
		if (!ret && errseq_check_and_advance(&sb->s_wb_err, &since))
			ret = -EIO;
		if (!ret) {
			ktime_get_coarse_real_ts64(&args.ts);
			ret = nxfs_run_changing(sbi, nxfs_do_snapshot, &args);
		}
		err = thaw_super(sb, FREEZE_HOLDER_KERNEL, NULL);
		if (WARN_ON_ONCE(err) && !ret)
			ret = err;
		if (ret != -ENOSPC || round)
			break;
		sb_start_write(sb);
		nxfs_make_room(sbi, NULL, true, NXFS_SNAPSHOT_ROOM);
		sb_end_write(sb);
	}
	mutex_unlock(&sbi->snapshot_lock);
	return ret;
}

static int nxfs_ioc_snapshot(struct file *file,
			     struct nxfs_ioc_snapshot __user *arg)
{
	struct nxfs_ioc_snapshot *req;
	int ret;

	req = memdup_user(arg, sizeof(*req));
	if (IS_ERR(req))
		return PTR_ERR(req);
	ret = -EINVAL;
	if ((req->flags & ~NXFS_IOC_READ_ONLY) || !req->name_len)
		goto out;
	ret = -ENAMETOOLONG;
	if (req->name_len > NXFS_IOC_NAME_MAX)
		goto out;
	/* Not on a mount that is read-only; and it waits for fsfreeze(8). */
	ret = mnt_want_write_file(file);
	if (ret)
		goto out;
	mnt_drop_write_file(file);
	ret = nxfs_snapshot(file_inode(file)->i_sb, req);
	if (!ret && put_user(req->id, &arg->id))
		ret = -EFAULT;
out:
	kfree(req);
	return ret;
}

struct nxfs_delete_args {
	u64 id;
	struct timespec64 ts;
};

static int nxfs_do_delete_subvol(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_delete_args *a = opaque;

	return nxfs_k_delete_subvol(sbi->core, a->id, a->ts.tv_sec,
				    a->ts.tv_nsec);
}

static int nxfs_ioc_delete(struct file *file,
			   struct nxfs_ioc_delete __user *arg)
{
	struct super_block *sb = file_inode(file)->i_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_delete_args args;
	struct nxfs_ioc_delete req;
	int ret;

	if (copy_from_user(&req, arg, sizeof(req)))
		return -EFAULT;
	if (req.reserved)
		return -EINVAL;
	ret = mnt_want_write_file(file);
	if (ret)
		return ret;
	ret = nxfs_check_writable(sb);
	if (!ret) {
		args.id = req.id;
		ktime_get_coarse_real_ts64(&args.ts);
		ret = nxfs_run_using_space(sbi, nxfs_do_delete_subvol, &args,
					   true);
	}
	/* Also with "sync": the space does not come back by itself. */
	if (!ret && sbi->wq)
		mod_delayed_work(sbi->wq, &sbi->commit_work, 0);
	mnt_drop_write_file(file);
	return ret;
}

/*
 * --- What the core gives out bit by bit: `send` and `fsck --online` ---
 *
 * A descriptor of its own, whose file holds that of the call, and with it the
 * mount. Between two reads the core keeps no more than names and numbers, so
 * the volume can be used as always; only snapshots that are being sent cannot
 * be deleted.
 */
#define NXFS_STREAM_BUF	SZ_64K

struct nxfs_stream;

struct nxfs_stream_kind {
	const char *name;
	/* -EAGAIN: nothing yet; 0 with *@len 0: complete. */
	int (*read)(struct nxfs_k *fs, struct nxfs_stream *st,
		    nxfs_size_t *len);
	void (*end)(struct nxfs_k *fs, struct nxfs_stream *st);
	/* After an error, with *@len bytes in the buffer; can be NULL. */
	void (*failed)(struct nxfs_stream *st, int err, size_t len);
};

struct nxfs_stream {
	const struct nxfs_stream_kind *kind;
	struct file *on;	/* a file of the volume */
	union {
		struct nxfs_k_send *send;
		struct nxfs_k_check *check;
	};
	struct mutex lock;	/* one read at a time */
	u64 id;			/* of the snapshot */
	int error;		/* there is no more after it */
	bool reported;		/* the check has ended: the rest is its report */
	unsigned char *buf;
	size_t got, given;	/* what is in @buf, and given to the reader */
};

struct nxfs_stream_args {
	struct nxfs_stream *st;
	size_t len;
};

static struct super_block *nxfs_stream_sb(struct nxfs_stream *st)
{
	return file_inode(st->on)->i_sb;
}

static int nxfs_do_stream_read(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_stream_args *a = opaque;

	return a->st->kind->read(sbi->core, a->st, &a->len);
}

static int nxfs_do_stream_end(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_stream_args *a = opaque;

	a->st->kind->end(sbi->core, a->st);
	return 0;
}

static ssize_t nxfs_stream_read(struct file *file, char __user *to,
				size_t count, loff_t *pos)
{
	struct nxfs_stream *st = file->private_data;
	struct nxfs_sb_info *sbi = nxfs_sbi(nxfs_stream_sb(st));
	struct nxfs_stream_args args = { .st = st };
	ssize_t ret;

	(void)pos;
	if (!count)
		return 0;
	if (mutex_lock_interruptible(&st->lock))
		return -ERESTARTSYS;
	ret = st->error;
	while (!ret && st->given == st->got) {
		if (signal_pending(current)) {
			ret = -ERESTARTSYS;
			goto out;
		}
		args.len = NXFS_STREAM_BUF;
		ret = nxfs_run_changing(sbi, nxfs_do_stream_read, &args);
		if (ret == -EAGAIN) {
			ret = 0;
			cond_resched();
			continue;
		}
		if (ret) {
			st->error = ret;
			if (st->kind->failed)
				st->kind->failed(st, ret, args.len);
			break;
		}
		if (!args.len)		/* the end, also for the next read */
			goto out;
		st->got = args.len;
		st->given = 0;
	}
	if (!ret) {
		count = min(count, st->got - st->given);
		if (copy_to_user(to, st->buf + st->given, count)) {
			ret = -EFAULT;
			goto out;
		}
		st->given += count;
		ret = count;
	}
out:
	mutex_unlock(&st->lock);
	return ret;
}

static void nxfs_stream_free(struct nxfs_stream *st)
{
	fput(st->on);
	kvfree(st->buf);
	kfree(st);
}

static int nxfs_stream_release(struct inode *inode, struct file *file)
{
	struct nxfs_stream *st = file->private_data;
	struct nxfs_stream_args args = { .st = st };

	(void)inode;
	nxfs_run_changing(nxfs_sbi(nxfs_stream_sb(st)), nxfs_do_stream_end,
			  &args);
	nxfs_stream_free(st);
	return 0;
}

static const struct file_operations nxfs_stream_fops = {
	.owner = THIS_MODULE,
	.read = nxfs_stream_read,
	.release = nxfs_stream_release,
};

static struct nxfs_stream *nxfs_stream_new(const struct nxfs_stream_kind *kind,
					   struct file *file)
{
	struct nxfs_stream *st = kzalloc(sizeof(*st), GFP_KERNEL);

	if (!st)
		return NULL;
	st->buf = kvmalloc(NXFS_STREAM_BUF, GFP_KERNEL);
	if (!st->buf) {
		kfree(st);
		return NULL;
	}
	mutex_init(&st->lock);
	st->kind = kind;
	st->on = get_file(file);
	return st;
}

/* A descriptor for @st, which the core has begun. It is freed after an error. */
static int nxfs_stream_fd(struct nxfs_stream *st)
{
	struct nxfs_stream_args args = { .st = st };
	struct file *stream;
	int ret, fd;

	fd = get_unused_fd_flags(O_CLOEXEC);
	ret = fd;
	if (fd < 0)
		goto end;
	stream = anon_inode_getfile(st->kind->name, &nxfs_stream_fops, st,
				    O_RDONLY);
	ret = PTR_ERR_OR_ZERO(stream);
	if (ret) {
		put_unused_fd(fd);
		goto end;
	}
	/* It has no position: no lseek(), no pread(). */
	stream_open(file_inode(stream), stream);
	fd_install(fd, stream);
	return fd;
end:
	nxfs_run_changing(nxfs_sbi(nxfs_stream_sb(st)), nxfs_do_stream_end,
			  &args);
	nxfs_stream_free(st);
	return ret;
}

struct nxfs_send_args {
	struct nxfs_stream *st;
	struct nxfs_ioc_send req;
};

static int nxfs_do_send_begin(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_send_args *a = opaque;

	return nxfs_k_send_begin(sbi->core, a->req.id, a->req.parent,
				 a->req.flags & NXFS_IOC_SEND_LZ4,
				 &a->st->send);
}

static int nxfs_send_read(struct nxfs_k *fs, struct nxfs_stream *st,
			  nxfs_size_t *len)
{
	return nxfs_k_send_read(fs, st->send, st->buf, len);
}

static void nxfs_send_end(struct nxfs_k *fs, struct nxfs_stream *st)
{
	nxfs_k_send_end(fs, st->send);
}

/* The buffer has the path of the file that could not be read. */
static void nxfs_send_failed(struct nxfs_stream *st, int err, size_t len)
{
	pr_err("nxfs (%s): sending subvolume %llu failed (error %d)%s%*pE\n",
	       nxfs_stream_sb(st)->s_id, st->id, err, len ? ": " : "",
	       (int)len, st->buf);
}

static const struct nxfs_stream_kind nxfs_send_kind = {
	.name = "[nxfs-send]",
	.read = nxfs_send_read,
	.end = nxfs_send_end,
	.failed = nxfs_send_failed,
};

static int nxfs_ioc_send(struct file *file, struct nxfs_ioc_send __user *arg)
{
	struct nxfs_send_args args;
	int ret;

	if (copy_from_user(&args.req, arg, sizeof(args.req)))
		return -EFAULT;
	if ((args.req.flags & ~NXFS_IOC_SEND_LZ4) || args.req.reserved)
		return -EINVAL;
	args.st = nxfs_stream_new(&nxfs_send_kind, file);
	if (!args.st)
		return -ENOMEM;
	args.st->id = args.req.id;
	ret = nxfs_run_changing(nxfs_sbi(file_inode(file)->i_sb),
				nxfs_do_send_begin, &args);
	if (ret) {
		nxfs_stream_free(args.st);
		return ret;
	}
	return nxfs_stream_fd(args.st);
}

static int nxfs_do_check_begin(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_stream *st = opaque;

	return nxfs_k_check_begin(sbi->core, &st->check);
}

static int nxfs_check_read(struct nxfs_k *fs, struct nxfs_stream *st,
			   nxfs_size_t *len)
{
	int ret = nxfs_k_check_read(fs, st->check, st->buf, len);

	/* What cannot be read any more is not damaged: no report about that. */
	if (!st->reported && READ_ONCE(nxfs_sbi(nxfs_stream_sb(st))->gone)) {
		*len = 0;
		return -EIO;
	}
	if (ret != -EAGAIN)
		st->reported = true;
	return ret;
}

static void nxfs_check_end(struct nxfs_k *fs, struct nxfs_stream *st)
{
	nxfs_k_check_end(fs, st->check);
}

static void nxfs_check_failed(struct nxfs_stream *st, int err, size_t len)
{
	(void)len;
	if (err == -EUCLEAN)
		pr_err("nxfs (%s): a check of the mounted volume has found damage\n",
		       nxfs_stream_sb(st)->s_id);
}

static const struct nxfs_stream_kind nxfs_check_kind = {
	.name = "[nxfs-check]",
	.read = nxfs_check_read,
	.end = nxfs_check_end,
	.failed = nxfs_check_failed,
};

static int nxfs_ioc_check(struct file *file, struct nxfs_ioc_check __user *arg)
{
	struct nxfs_ioc_check req;
	struct nxfs_stream *st;
	int ret;

	if (copy_from_user(&req, arg, sizeof(req)))
		return -EFAULT;
	if (req.flags || req.reserved)
		return -EINVAL;
	st = nxfs_stream_new(&nxfs_check_kind, file);
	if (!st)
		return -ENOMEM;
	ret = nxfs_run_changing(nxfs_sbi(file_inode(file)->i_sb),
				nxfs_do_check_begin, st);
	if (ret) {
		nxfs_stream_free(st);
		return ret;
	}
	return nxfs_stream_fd(st);
}

/* So many at a time: the core has the lock of the volume for them. */
#define NXFS_LIST_MAX	32U

static int nxfs_ioc_list(struct super_block *sb,
			 struct nxfs_ioc_list __user *arg)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_k_subvol_info *info;
	struct nxfs_ioc_subvol __user *to;
	struct nxfs_ioc_list req;
	u32 done = 0, n, want;
	int ret;

	if (copy_from_user(&req, arg, sizeof(req)))
		return -EFAULT;
	if (req.reserved)
		return -EINVAL;
	info = kvcalloc(NXFS_LIST_MAX, sizeof(*info), GFP_KERNEL);
	if (!info)
		return -ENOMEM;
	to = u64_to_user_ptr(req.subvols);
	do {
		want = min(req.count - done, NXFS_LIST_MAX);
		n = want;
		nxfs_lock(sbi);
		ret = nxfs_k_subvols(sbi->core, req.after, info, &n,
				     &req.default_id);
		nxfs_unlock(sbi);
		if (ret)
			goto out;
		if (n && copy_to_user(to + done, info, n * sizeof(*info))) {
			ret = -EFAULT;
			goto out;
		}
		if (n)
			req.after = info[n - 1].id;
		done += n;
		if (fatal_signal_pending(current)) {
			ret = -EINTR;
			goto out;
		}
		cond_resched();
	} while (n == want && done < req.count);
	req.count = done;
	req.mounted_id = sbi->subvol;
	if (copy_to_user(arg, &req, sizeof(req)))
		ret = -EFAULT;
out:
	kvfree(info);
	return ret;
}

static long nxfs_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct super_block *sb = file_inode(file)->i_sb;
	u32 how;

	switch (cmd) {
	case NXFS_IOC_SHUTDOWN:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		if (get_user(how, (u32 __user *)arg))
			return -EFAULT;
		return nxfs_shutdown(sb, how);
	case FITRIM:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		return nxfs_trim(sb, (struct fstrim_range __user *)arg);
	case NXFS_IOC_SNAPSHOT:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		return nxfs_ioc_snapshot(file, (void __user *)arg);
	case NXFS_IOC_DELETE:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		return nxfs_ioc_delete(file, (void __user *)arg);
	case NXFS_IOC_LIST:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		return nxfs_ioc_list(sb, (void __user *)arg);
	case NXFS_IOC_SEND:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		return nxfs_ioc_send(file, (void __user *)arg);
	case NXFS_IOC_CHECK:
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		return nxfs_ioc_check(file, (void __user *)arg);
	default:
		return -ENOTTY;
	}
}

static const struct file_operations nxfs_file_fops = {
	.owner = THIS_MODULE,
	.llseek = nxfs_llseek,
	.read_iter = nxfs_read_iter,
	.write_iter = nxfs_write_iter,
	.splice_read = nxfs_splice_read,
	.splice_write = iter_file_splice_write,
	.mmap_prepare = nxfs_file_mmap_prepare,
	.open = nxfs_file_open,
	.release = nxfs_release,
	.fallocate = nxfs_fallocate,
	.remap_file_range = nxfs_remap_file_range,
	.fsync = nxfs_fsync,
	.unlocked_ioctl = nxfs_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

static const struct file_operations nxfs_dir_fops = {
	.owner = THIS_MODULE,
	.llseek = generic_file_llseek,
	.read = generic_read_dir,
	.iterate_shared = nxfs_iterate_shared,
	.fsync = nxfs_fsync,
	.unlocked_ioctl = nxfs_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

static int nxfs_statfs(struct dentry *dentry, struct kstatfs *buf)
{
	struct super_block *sb = dentry->d_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_k_statfs stat;
	u64 dirty;
	int ret;

	nxfs_lock(sbi);
	ret = nxfs_k_statfs(sbi->core, &stat);
	/* Pages the core has not written yet. */
	dirty = nxfs_space_pages(&sbi->space);
	nxfs_unlock(sbi);
	if (ret)
		return ret;
	buf->f_type = NXFS_K_MAGIC;
	buf->f_fsid = uuid_to_fsid(sb->s_uuid.b);
	buf->f_bsize = stat.block_size;
	buf->f_frsize = stat.block_size;
	buf->f_blocks = stat.total_blocks;
	buf->f_bfree = stat.free_blocks - min(stat.free_blocks, dirty);
	buf->f_bavail = stat.available_blocks -
			min(stat.available_blocks, dirty);
	buf->f_files = 0;
	buf->f_ffree = 0;
	buf->f_namelen = 255;
	buf->f_flags = sb_rdonly(sb) ? ST_RDONLY : 0;
	return 0;
}

static int nxfs_show_options(struct seq_file *m, struct dentry *root)
{
	struct super_block *sb = root->d_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);

	if (!sbi->sync_mount && !(sb->s_flags & SB_SYNCHRONOUS) &&
	    sbi->commit_secs != NXFS_DEFAULT_COMMIT_SECS)
		seq_printf(m, ",commit=%u", sbi->commit_secs);
	if (sbi->discard)
		seq_puts(m, ",discard");
	if (sbi->compress)
		seq_puts(m, ",compress");
	if (sbi->atime_mode == 2)
		seq_puts(m, ",strictatime");
	/* So that mount(8) can pass it on again: it ends an option at a comma. */
	if (sbi->subvol_name && !strpbrk(sbi->subvol_name, ",\""))
		seq_show_option(m, "subvol", sbi->subvol_name);
	else if (sbi->subvol_name || sbi->subvol_id)
		seq_printf(m, ",subvolid=%llu", sbi->subvol);
	return 0;
}

static int nxfs_do_umount_clean(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_time_args *a = opaque;
	unsigned long end;
	int ret, more = 0;
	u64 left = 0;

	if (!sbi->core)
		return 0;
	if (!atomic_read(&sbi->aborted) && sbi->writable) {
		ret = nxfs_k_commit_batch(sbi->core, a->ts.tv_sec,
					  a->ts.tv_nsec);
		if (!ret)
			(void)nxfs_reclaim_step(sbi, NXFS_UMOUNT_RECLAIM_BUDGET,
						&a->ts, &more);
		/* What still waits after a second, fstrim(8) finds. */
		end = jiffies + HZ;
		do {
			if (!sbi->discard ||
			    nxfs_k_discard_some(sbi->core, NXFS_DISCARD_RANGES,
						&left))
				left = 0;
		} while (left && time_before(jiffies, end));
	}
	nxfs_tell_faults(sbi);
	ret = nxfs_k_umount_clean(sbi->core, a->ts.tv_sec, a->ts.tv_nsec);
	sbi->core = NULL;
	if (ret)
		nxfs_abort_sb(sbi, ret, "umount");
	sbi->writable = false;
	return ret;
}

static unsigned long nxfs_shrink_count(struct shrinker *shrinker,
				       struct shrink_control *sc)
{
	struct nxfs_sb_info *sbi = shrinker->private_data;

	if (!(sc->gfp_mask & __GFP_FS))
		return 0;
	return READ_ONCE(sbi->cache_nodes);
}

static unsigned long nxfs_shrink_scan(struct shrinker *shrinker,
				      struct shrink_control *sc)
{
	struct nxfs_sb_info *sbi = shrinker->private_data;
	unsigned int nofs_flags;
	size_t freed, left = 0;

	if (!(sc->gfp_mask & __GFP_FS))
		return SHRINK_STOP;
	if (!sc->nr_to_scan)
		return 0;
	if (!mutex_trylock(&sbi->lock))
		return SHRINK_STOP;
	nofs_flags = memalloc_nofs_save();
	if (!sbi->core || nxfs_k_is_dead(sbi->core)) {
		WRITE_ONCE(sbi->cache_nodes, 0);
		memalloc_nofs_restore(nofs_flags);
		mutex_unlock(&sbi->lock);
		return SHRINK_STOP;
	}
	freed = nxfs_k_shrink_cache(sbi->core, sc->nr_to_scan, &left);
	if (unlikely(nxfs_k_is_dead(sbi->core))) {
		nxfs_io_drop(&sbi->io);
		nxfs_abort_sb(sbi, -EIO, "a call that has panicked");
		left = 0;
	}
	WRITE_ONCE(sbi->cache_nodes, left);
	memalloc_nofs_restore(nofs_flags);
	mutex_unlock(&sbi->lock);
	return freed ? freed : SHRINK_STOP;
}

static void nxfs_put_super(struct super_block *sb)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	unsigned int nofs_flags;

	if (!sbi)
		return;
	if (sbi->shrinker) {
		shrinker_free(sbi->shrinker);
		sbi->shrinker = NULL;
	}
	if (sbi->wq) {
		cancel_delayed_work_sync(&sbi->commit_work);
		cancel_delayed_work_sync(&sbi->discard_work);
		flush_work(&sbi->gone_work);
	}

	if (sbi->core) {
		if (sbi->writable && !atomic_read(&sbi->aborted) && sbi->wq) {
			struct nxfs_time_args args;

			ktime_get_coarse_real_ts64(&args.ts);
			(void)nxfs_run_on_worker(sbi, nxfs_do_umount_clean,
						 &args, 0, 0);
		} else {
			nofs_flags = memalloc_nofs_save();
			nxfs_tell_faults(sbi);
			nxfs_k_umount(sbi->core);
			sbi->core = NULL;
			memalloc_nofs_restore(nofs_flags);
		}
	}
	nxfs_destroy_queues(sbi);
	WARN_ON_ONCE(sbi->space.pages || sbi->space.calls);
	if (atomic_read(&sbi->aborted))
		nxfs_io_drop(&sbi->io);
	nxfs_io_exit(&sbi->io);
	nxfs_wb_run_free(sbi->wb_reserve);
	sb->s_fs_info = NULL;
	kfree(sbi->subvol_name);
	kfree(sbi);
	nxfs_tell_moved();
}

static int nxfs_sync_fs(struct super_block *sb, int wait)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_time_args args;
	int ret;

	/* After an abort, syncfs always returns -EIO. */
	if (nxfs_is_over(sbi))
		return -EIO;
	if (sb_rdonly(sb))
		return 0;
	if (!wait) {
		if (!atomic_read(&sbi->frozen))
			mod_delayed_work(sbi->wq, &sbi->commit_work, 0);
		return 0;
	}
	ktime_get_coarse_real_ts64(&args.ts);
	ret = nxfs_run_changing(sbi, nxfs_do_commit_batch, &args);
	if (nxfs_is_over(sbi))
		return -EIO;
	return ret;
}

static int nxfs_unfreeze_fs(struct super_block *sb)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);

	atomic_set(&sbi->frozen, 0);
	smp_mb(); /* either this or nxfs_abort_sb() sees the other's flag */
	if (atomic_read(&sbi->aborted))
		sb->s_flags |= SB_RDONLY;
	else if (!sb_rdonly(sb))
		nxfs_arm_commit_work(sbi, sbi->commit_secs * HZ);
	return 0;
}

static int nxfs_freeze_fs(struct super_block *sb)
{
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_time_args args;
	int ret;

	if (nxfs_is_over(sbi))
		return -EIO;
	if (sb_rdonly(sb))
		return 0;

	atomic_set(&sbi->frozen, 1);
	cancel_delayed_work_sync(&sbi->commit_work);

	ktime_get_coarse_real_ts64(&args.ts);
	ret = nxfs_run_changing(sbi, nxfs_do_commit_batch, &args);
	if (ret || nxfs_is_over(sbi)) {
		(void)nxfs_unfreeze_fs(sb);
		return nxfs_is_over(sbi) ? -EIO : ret;
	}
	return 0;
}

static const struct super_operations nxfs_super_ops = {
	.alloc_inode = nxfs_alloc_inode,
	.free_inode = nxfs_free_inode,
	.write_inode = nxfs_write_inode,
	.evict_inode = nxfs_evict_inode,
	.statfs = nxfs_statfs,
	.show_options = nxfs_show_options,
	.put_super = nxfs_put_super,
	.sync_fs = nxfs_sync_fs,
	.freeze_fs = nxfs_freeze_fs,
	.unfreeze_fs = nxfs_unfreeze_fs,
	.shutdown = nxfs_device_gone,
};

/* --- Mount options & fs_context --- */

enum {
	Opt_commit,
	Opt_discard,
	Opt_compress,
	Opt_noatime,
	Opt_relatime,
	Opt_strictatime,
	Opt_nodiratime,
	Opt_norecovery,
	Opt_subvol,
	Opt_subvolid,
};

static const struct fs_parameter_spec nxfs_fs_parameters[] = {
	fsparam_u32("commit", Opt_commit),
	fsparam_flag_no("discard", Opt_discard),
	fsparam_flag_no("compress", Opt_compress),
	fsparam_flag("noatime", Opt_noatime),
	fsparam_flag("relatime", Opt_relatime),
	fsparam_flag("strictatime", Opt_strictatime),
	fsparam_flag("nodiratime", Opt_nodiratime),
	fsparam_flag("norecovery", Opt_norecovery),
	fsparam_string("subvol", Opt_subvol),
	fsparam_string("subvolid", Opt_subvolid),
	{}
};

static int nxfs_parse_param(struct fs_context *fc, struct fs_parameter *param)
{
	struct nxfs_fs_context *ctx = fc->fs_private;
	struct fs_parse_result result;
	u64 id;
	int opt;

	opt = fs_parse(fc, nxfs_fs_parameters, param, &result);
	if (opt < 0)
		return opt;

	switch (opt) {
	case Opt_commit:
		if (result.uint_32 > NXFS_MAX_COMMIT_SECS)
			return invalf(fc, "nxfs: commit interval %u exceeds %u s",
				      result.uint_32, NXFS_MAX_COMMIT_SECS);
		ctx->commit_secs = result.uint_32 ? result.uint_32 :
						    NXFS_DEFAULT_COMMIT_SECS;
		return 0;
	case Opt_discard:
		ctx->discard = !result.negated;
		return 0;
	case Opt_compress:
		ctx->compress = !result.negated;
		return 0;
	case Opt_noatime:
		ctx->atime_mode = 1;
		ctx->atime_set = true;
		fc->sb_flags |= SB_NOATIME;
		fc->sb_flags_mask |= SB_NOATIME;
		return 0;
	case Opt_relatime:
		ctx->atime_mode = 0;
		ctx->atime_set = true;
		fc->sb_flags &= ~SB_NOATIME;
		fc->sb_flags_mask |= SB_NOATIME;
		return 0;
	case Opt_strictatime:
		ctx->atime_mode = 2;
		ctx->atime_set = true;
		fc->sb_flags &= ~SB_NOATIME;
		fc->sb_flags_mask |= SB_NOATIME;
		return 0;
	case Opt_nodiratime:
		ctx->nodiratime = true;
		fc->sb_flags |= SB_NODIRATIME;
		fc->sb_flags_mask |= SB_NODIRATIME;
		return 0;
	case Opt_norecovery:
		ctx->norecovery = true;
		return 0;
	case Opt_subvol:
		if (ctx->subvol_id ||
		    (ctx->subvol_name && strcmp(ctx->subvol_name, param->string)))
			return invalf(fc, "nxfs: a mount shows one subvolume");
		kfree(ctx->subvol_name);
		ctx->subvol_name = param->string;
		param->string = NULL;
		return 0;
	case Opt_subvolid:
		/* Always decimal: for fsparam_u64, 0400 is an octal number. */
		if (!isdigit(param->string[0]) ||
		    kstrtou64(param->string, 10, &id) || !id)
			return invalf(fc, "nxfs: no subvolume has the number %s",
				      param->string);
		if (ctx->subvol_name || (ctx->subvol_id && ctx->subvol_id != id))
			return invalf(fc, "nxfs: a mount shows one subvolume");
		ctx->subvol_id = id;
		return 0;
	default:
		return -EINVAL;
	}
}

static void nxfs_build_core_opts(struct nxfs_k_mount_opts *kopts,
				 bool rdonly, bool sync_mount, bool nodiratime,
				 const struct nxfs_fs_context *ctx,
				 const struct timespec64 *ts)
{
	memset(kopts, 0, sizeof(*kopts));
	/*
	 * Always pass NXFS_K_MNT_NOATIME to the Rust core so read-only calls
	 * (nxfs_k_read / nxfs_k_readdir) never write inside ReadOnly alloc ctx;
	 * VFS owns atime policy (WRITE_DESIGN.md, section 9).
	 */
	kopts->flags = NXFS_K_MNT_NOATIME;
	if (rdonly) {
		kopts->flags |= NXFS_K_MNT_RDONLY;
	} else {
		kopts->flags |= NXFS_K_MNT_DEFER_RECLAIM;
		if (sync_mount)
			kopts->flags |= NXFS_K_MNT_SYNC;
	}
	if (nodiratime)
		kopts->flags |= NXFS_K_MNT_NODIRATIME;
	if (ctx->discard)
		kopts->flags |= NXFS_K_MNT_DISCARD;
	if (ctx->compress)
		kopts->flags |= NXFS_K_MNT_COMPRESS;
	kopts->max_dirty_nodes = NXFS_DEFAULT_MAX_DIRTY_NODES;
	kopts->cache_mib = clamp(totalram_pages() >> (20 - PAGE_SHIFT + 6),
				 NXFS_CACHE_MIN_MIB, NXFS_CACHE_MAX_MIB);
	kopts->now_sec = ts->tv_sec;
	kopts->now_nsec = ts->tv_nsec;
}

static void nxfs_which_subvol(struct nxfs_k_subvol *which,
			      const struct nxfs_fs_context *ctx)
{
	which->name = ctx->subvol_name;
	which->name_len = ctx->subvol_name ? strlen(ctx->subvol_name) : 0;
	which->id = ctx->subvol_id;
}

struct nxfs_mount_args {
	u64 blocks;
	struct nxfs_k_mount_opts kopts;
	struct nxfs_k_subvol which;
	struct nxfs_k_attr root_attr;
};

static int nxfs_do_mount(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_mount_args *a = opaque;
	int ret;

	ret = nxfs_k_mount_ex(sbi, a->blocks, &a->kopts, &sbi->core);
	if (!ret)
		ret = nxfs_k_same_subvol(sbi->core, &a->which, &sbi->subvol);
	if (!ret)
		ret = nxfs_k_root(sbi->core, &a->root_attr);
	return ret;
}

/* The number alone does not tell a user what to do. */
static void nxfs_mount_failed(struct super_block *sb, int err, int flags,
			      bool compress)
{
	const char *why;

	switch (err) {
	case -EINVAL:
		/* The kernel tries each file system on a root device. */
		if (flags & SB_SILENT)
			return;
		why = "no NXFS volume, or an option that does not fit it";
		break;
	case -EUCLEAN:
		why = "the volume is damaged: 'nxfs fsck' tells more";
		break;
	case -EOPNOTSUPP:
		why = compress ?
		      "compress needs a volume made with --lz4, or it uses something that this version does not know" :
		      "it uses something that this version does not know; 'nxfs features' names it";
		break;
	case -ENOKEY:
		why = "the subvolume is encrypted";
		break;
	case -ENOENT:
		why = "there is no such subvolume";
		break;
	case -EROFS:
		why = "it can only be mounted read-only (-o ro)";
		break;
	case -EIO:
		why = "the device cannot be read or written";
		break;
	default:
		why = "no more is known";
		break;
	}
	pr_err("nxfs (%s): not mounted: %s (error %d)\n", sb->s_id, why, err);
}

static int nxfs_fill_super(struct super_block *sb, struct fs_context *fc)
{
	struct nxfs_fs_context *ctx = fc->fs_private;
	struct nxfs_sb_info *sbi = NULL;
	struct nxfs_mount_args *margs = NULL;
	struct inode *root_inode;
	unsigned char uuid[UUID_SIZE];
	struct timespec64 ts;
	bool rdonly = sb_rdonly(sb);
	bool sync_mount = (sb->s_flags & SB_SYNCHRONOUS) != 0;
	u64 sectors, blocks;
	int ret;

	if (!rdonly && bdev_read_only(sb->s_bdev))
		return -EACCES;
	/* After -EACCES, for which mount(8) tries again with "ro". */
	if (ctx->norecovery && !rdonly)
		return invalf(fc, "nxfs: norecovery requires ro");

	ret = sb_set_blocksize(sb, NXFS_K_BLOCK_SIZE);
	if (!ret)
		return -EIO;
	sb->s_blocksize_bits = 12;
	sb->s_magic = NXFS_K_MAGIC;
	sb->s_maxbytes = MAX_LFS_FILESIZE;
	sb->s_time_gran = 1;
	sb->s_op = &nxfs_super_ops;
	sb->s_xattr = nxfs_xattr_handlers;
	sb->s_export_op = &nxfs_export_ops;
	sb->s_flags |= SB_POSIXACL;
	sb->s_iflags |= SB_I_NOIDMAP;

	sectors = bdev_nr_sectors(sb->s_bdev);
	/* A partition need not end on a block: FUSE leaves the rest unused, too. */
	blocks = sectors >> 3;
	if (!blocks) {
		nxfs_mount_failed(sb, -EINVAL, fc->sb_flags, false);
		return -EINVAL;
	}

	sbi = kzalloc(sizeof(*sbi), GFP_KERNEL | __GFP_NOWARN);
	if (!sbi)
		return -ENOMEM;
	margs = kzalloc(sizeof(*margs), GFP_KERNEL | __GFP_NOWARN);
	if (!margs) {
		kfree(sbi);
		return -ENOMEM;
	}

	ret = nxfs_io_init(&sbi->io, sb->s_bdev);
	if (ret) {
		kfree(margs);
		kfree(sbi);
		return ret;
	}
	sbi->sb = sb;
	mutex_init(&sbi->lock);
	spin_lock_init(&sbi->space.lock);
	mutex_init(&sbi->wb_reserve_lock);
	mutex_init(&sbi->snapshot_lock);
	atomic_set(&sbi->aborted, 0);
	atomic_set(&sbi->frozen, 0);
	INIT_DELAYED_WORK(&sbi->commit_work, nxfs_commit_work_fn);
	INIT_DELAYED_WORK(&sbi->discard_work, nxfs_discard_work_fn);
	INIT_WORK(&sbi->gone_work, nxfs_gone_work_fn);
	sbi->writable = !rdonly;
	sbi->discard = ctx->discard;
	sbi->compress = ctx->compress;
	sbi->sync_mount = sync_mount;
	sbi->commit_secs = ctx->commit_secs;
	sbi->atime_mode = (sb->s_flags & SB_NOATIME) ? 1 : ctx->atime_mode;
	sbi->nodiratime = ctx->nodiratime || (sb->s_flags & SB_NODIRATIME);

	if (!rdonly) {
		ret = nxfs_reserve_wb_run(sbi);
		if (ret)
			goto out_free;
	}

	/*
	 * For calls from a deep stack and the periodic commit; intentionally
	 * NOT WQ_FREEZABLE so freeze_fs / put_super can flush commit_work
	 * without deadlocking against freezer order (WRITE_DESIGN.md, section 6).
	 */
	sbi->wq = alloc_workqueue("nxfs-%s", WQ_MEM_RECLAIM | WQ_UNBOUND, 1,
				  sb->s_id);
	/*
	 * What runs on the first two may wait for the last one. In one queue
	 * its only rescuer could wait for itself when memory is short.
	 */
	sbi->call_wq = alloc_workqueue("nxfs-call-%s", WQ_MEM_RECLAIM |
				       WQ_UNBOUND | WQ_HIGHPRI, 0, sb->s_id);
	sbi->stack_wq = alloc_workqueue("nxfs-stack-%s", WQ_MEM_RECLAIM |
					WQ_UNBOUND | WQ_HIGHPRI, 0, sb->s_id);
	if (!sbi->wq || !sbi->call_wq || !sbi->stack_wq) {
		nxfs_destroy_queues(sbi);
		ret = -ENOMEM;
		goto out_free;
	}
	sb->s_fs_info = sbi;

	ktime_get_coarse_real_ts64(&ts);
	margs->blocks = blocks;
	nxfs_build_core_opts(&margs->kopts, rdonly, sync_mount, sbi->nodiratime,
			     ctx, &ts);
	nxfs_which_subvol(&margs->which, ctx);
	margs->kopts.subvol = &margs->which;

	/* Mounts are rare, and need the most stack of all. */
	ret = nxfs_run_on_worker(sbi, nxfs_do_mount, margs, 0, 0);
	if (ret)
		goto out_core;

	ret = nxfs_k_public_uuid(sbi->core, uuid);
	if (ret)
		goto out_core;
	super_set_uuid(sb, uuid, sizeof(uuid));

	sbi->shrinker = shrinker_alloc(0, "nxfs-%s", sb->s_id);
	if (!sbi->shrinker) {
		ret = -ENOMEM;
		goto out_core;
	}
	sbi->shrinker->count_objects = nxfs_shrink_count;
	sbi->shrinker->scan_objects = nxfs_shrink_scan;
	sbi->shrinker->seeks = DEFAULT_SEEKS;
	sbi->shrinker->private_data = sbi;

	root_inode = nxfs_iget(sb, &margs->root_attr, 0);
	if (IS_ERR(root_inode)) {
		ret = PTR_ERR(root_inode);
		goto out_core;
	}
	sb->s_root = d_make_root(root_inode);
	if (!sb->s_root) {
		ret = -ENOMEM;
		goto out_core;
	}

	shrinker_register(sbi->shrinker);
	kfree(margs);
	sbi->subvol_id = ctx->subvol_id;
	sbi->subvol_name = ctx->subvol_name;
	ctx->subvol_name = NULL;
	ctx->filled = true;
	/* Reclaim any crash-leftover orphans promptly on RW mount. */
	if (!rdonly)
		nxfs_arm_commit_work(sbi, HZ / 4);
	return 0;

out_core:
	nxfs_mount_failed(sb, ret, fc->sb_flags, ctx->compress);
	if (sbi->shrinker) {
		shrinker_free(sbi->shrinker);
		sbi->shrinker = NULL;
	}
	if (sbi->core) {
		unsigned int nofs_flags = memalloc_nofs_save();

		nxfs_tell_faults(sbi);
		nxfs_k_umount(sbi->core);
		sbi->core = NULL;
		memalloc_nofs_restore(nofs_flags);
	}
	nxfs_io_drop(&sbi->io);
	nxfs_destroy_queues(sbi);
out_free:
	nxfs_io_exit(&sbi->io);
	nxfs_wb_run_free(sbi->wb_reserve);
	sb->s_fs_info = NULL;
	kfree(margs);
	kfree(sbi);
	return ret;
}

struct nxfs_same_subvol_args {
	struct nxfs_k_subvol which;
	u64 id;
};

static int nxfs_do_same_subvol(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_same_subvol_args *a = opaque;

	return nxfs_k_same_subvol(sbi->core, &a->which, &a->id);
}

/* Whether the options of @fc ask for the subvolume that is mounted already. */
static int nxfs_check_subvol(struct fs_context *fc, struct nxfs_sb_info *sbi)
{
	struct nxfs_fs_context *ctx = fc->fs_private;
	struct nxfs_same_subvol_args args = {};
	int ret;

	/* Without the volume, which may take no calls any more. */
	if (ctx->subvol_name) {
		if (sbi->subvol_name &&
		    !strcmp(ctx->subvol_name, sbi->subvol_name))
			return 0;
	} else if (ctx->subvol_id) {
		if (ctx->subvol_id == sbi->subvol)
			return 0;
	} else if (!sbi->subvol_name && !sbi->subvol_id) {
		return 0;
	}
	nxfs_which_subvol(&args.which, ctx);
	ret = nxfs_run_on_worker(sbi, nxfs_do_same_subvol, &args, 0, 0);
	if (ret == -EBUSY)
		errorf(fc, "nxfs: another subvolume of the volume is mounted");
	else if (ret == -ENOENT)
		errorf(fc, "nxfs: there is no such subvolume");
	return ret;
}

static int nxfs_get_tree(struct fs_context *fc)
{
	struct nxfs_fs_context *ctx = fc->fs_private;
	struct super_block *sb;
	int ret;

	ret = get_tree_bdev(fc, nxfs_fill_super);
	if (ret || ctx->filled)
		return ret;
	/*
	 * The volume is mounted already. All its mounts have one superblock,
	 * which shows one subvolume: never another one than asked for.
	 */
	sb = fc->root->d_sb;
	if (ctx->norecovery && !(fc->sb_flags & SB_RDONLY))
		ret = invalf(fc, "nxfs: norecovery requires ro");
	else
		ret = nxfs_check_subvol(fc, nxfs_sbi(sb));
	if (ret) {
		dput(fc->root);
		fc->root = NULL;
		deactivate_locked_super(sb);
	}
	return ret;
}

struct nxfs_remount_args {
	bool want_ro;
	struct nxfs_k_mount_opts kopts;
};

static int nxfs_do_remount(struct nxfs_sb_info *sbi, void *opaque)
{
	struct nxfs_remount_args *a = opaque;
	bool prev_writable = sbi->writable;
	int ret;

	/* After a panic it takes no calls, and is read-only already. */
	if (a->want_ro && nxfs_k_is_dead(sbi->core))
		return 0;
	/* gone_work may not have run yet: nothing can be written any more. */
	if (a->want_ro && prev_writable && READ_ONCE(sbi->gone)) {
		struct nxfs_shutdown_args args = { .commit = false };

		ktime_get_coarse_real_ts64(&args.ts);
		nxfs_do_shutdown(sbi, &args);
	}
	if (!a->want_ro)
		WRITE_ONCE(sbi->writable, true);
	ret = nxfs_k_remount(sbi->core, &a->kopts);
	if (ret) {
		WRITE_ONCE(sbi->writable, prev_writable);
		return ret;
	}
	WRITE_ONCE(sbi->writable, !a->want_ro);
	return 0;
}

static int nxfs_reconfigure(struct fs_context *fc)
{
	struct super_block *sb = fc->root->d_sb;
	struct nxfs_sb_info *sbi = nxfs_sbi(sb);
	struct nxfs_fs_context *ctx = fc->fs_private;
	struct nxfs_remount_args args;
	struct timespec64 ts;
	bool cur_ro = sb_rdonly(sb);
	bool want_ro = (fc->sb_flags_mask & SB_RDONLY) ?
			       ((fc->sb_flags & SB_RDONLY) != 0) : cur_ro;
	bool want_sync = (fc->sb_flags_mask & SB_SYNCHRONOUS) ?
				 ((fc->sb_flags & SB_SYNCHRONOUS) != 0) :
				 ((sb->s_flags & SB_SYNCHRONOUS) != 0);
	bool want_nodiratime = ctx->nodiratime ||
			       ((fc->sb_flags_mask & SB_NODIRATIME) ?
				((fc->sb_flags & SB_NODIRATIME) != 0) :
				((sb->s_flags & SB_NODIRATIME) != 0));
	int ret;

	if (ctx->norecovery && !want_ro)
		return invalf(fc, "nxfs: norecovery requires ro");
	if (ctx->subvol_name || ctx->subvol_id) {
		ret = nxfs_check_subvol(fc, sbi);
		if (ret)
			return ret;
	}
	if (!want_ro) {
		if (nxfs_is_over(sbi))
			return -EIO;
		if (bdev_read_only(sb->s_bdev))
			return -EACCES;
		ret = nxfs_reserve_wb_run(sbi);
		if (ret)
			return ret;
	}

	if (want_ro && !cur_ro) {
		/* Not read-only with changes that could not be written. */
		ret = sync_filesystem(sb);
		if (ret && !nxfs_is_over(sbi))
			return ret;
		cancel_delayed_work_sync(&sbi->commit_work);
	}

	ktime_get_coarse_real_ts64(&ts);
	args.want_ro = want_ro;
	nxfs_build_core_opts(&args.kopts, want_ro, want_sync, want_nodiratime,
			     ctx, &ts);
	ret = nxfs_run_on_worker(sbi, nxfs_do_remount, &args, 0, 0);
	if (ret == -EOPNOTSUPP && ctx->compress)
		errorf(fc, "nxfs: compress needs a volume made with --lz4");
	if (ret)
		return ret;

	sbi->commit_secs = ctx->commit_secs;
	sbi->discard = ctx->discard;
	sbi->compress = ctx->compress;
	sbi->sync_mount = want_sync;
	sbi->nodiratime = want_nodiratime;
	if (ctx->atime_set)
		sbi->atime_mode = ctx->atime_mode;
	else if (fc->sb_flags_mask & SB_NOATIME)
		sbi->atime_mode = (fc->sb_flags & SB_NOATIME) ? 1 : 0;

	if (!want_ro)
		nxfs_arm_commit_work(sbi, HZ / 4);
	return 0;
}

static void nxfs_free_fc(struct fs_context *fc)
{
	struct nxfs_fs_context *ctx = fc->fs_private;

	if (ctx)
		kfree(ctx->subvol_name);
	kfree(ctx);
}

static const struct fs_context_operations nxfs_context_ops = {
	.free = nxfs_free_fc,
	.parse_param = nxfs_parse_param,
	.get_tree = nxfs_get_tree,
	.reconfigure = nxfs_reconfigure,
};

static int nxfs_init_fs_context(struct fs_context *fc)
{
	struct nxfs_fs_context *ctx;

	ctx = kzalloc(sizeof(*ctx), GFP_KERNEL);
	if (!ctx)
		return -ENOMEM;

	if (fc->purpose == FS_CONTEXT_FOR_RECONFIGURE && fc->root) {
		struct nxfs_sb_info *sbi = nxfs_sbi(fc->root->d_sb);

		ctx->commit_secs = sbi->commit_secs;
		ctx->discard = sbi->discard;
		ctx->compress = sbi->compress;
		ctx->sync_mount = sbi->sync_mount;
		ctx->atime_mode = sbi->atime_mode;
		ctx->nodiratime = sbi->nodiratime;
	} else {
		ctx->commit_secs = NXFS_DEFAULT_COMMIT_SECS;
	}

	fc->fs_private = ctx;
	fc->ops = &nxfs_context_ops;
	return 0;
}

static struct file_system_type nxfs_fs_type = {
	.name = "nxfs",
	.fs_flags = FS_REQUIRES_DEV,
	.init_fs_context = nxfs_init_fs_context,
	.parameters = nxfs_fs_parameters,
	.kill_sb = kill_block_super,
	.owner = THIS_MODULE,
};
MODULE_ALIAS_FS("nxfs");

static int __init nxfs_init(void)
{
	int ret;

	nxfs_inode_cache = kmem_cache_create("nxfs_inode_cache",
					     sizeof(struct nxfs_inode_info), 0,
					     SLAB_RECLAIM_ACCOUNT | SLAB_ACCOUNT,
					     nxfs_inode_init_once);
	if (!nxfs_inode_cache)
		return -ENOMEM;

	/* Readers wait for it, also those that need memory to go on. */
	nxfs_read_wq = alloc_workqueue("nxfs-read", WQ_MEM_RECLAIM |
				       WQ_UNBOUND | WQ_HIGHPRI, 0);
	if (!nxfs_read_wq) {
		ret = -ENOMEM;
		goto out_cache;
	}
	ret = register_filesystem(&nxfs_fs_type);
	if (ret)
		goto out_read_wq;
	return 0;

out_read_wq:
	destroy_workqueue(nxfs_read_wq);
out_cache:
	kmem_cache_destroy(nxfs_inode_cache);
	return ret;
}

static void __exit nxfs_exit(void)
{
	unregister_filesystem(&nxfs_fs_type);
	destroy_workqueue(nxfs_read_wq);
	rcu_barrier();
	kmem_cache_destroy(nxfs_inode_cache);
	nxfs_inode_cache = NULL;
}

module_init(nxfs_init);
module_exit(nxfs_exit);

MODULE_AUTHOR("Vishal Bagade");
MODULE_DESCRIPTION("NXFS file system (experimental, for virtual machines only)");
MODULE_LICENSE("GPL");
