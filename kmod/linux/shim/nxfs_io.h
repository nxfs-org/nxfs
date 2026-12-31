/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
#ifndef NXFS_IO_H
#define NXFS_IO_H

#include <linux/bio.h>
#include <linux/blkdev.h>
#include <linux/completion.h>
#include <linux/list.h>
#include <linux/moduleparam.h>
#include <linux/spinlock.h>
#include <linux/wait.h>

/* A parameter of the module that makes something fail (NXFS_FAULTS=1). */
#ifdef NXFS_FAULTS
#define NXFS_FAULT_PARAM(name, var, type, desc)		\
	module_param_named(name, var, type, 0644);	\
	MODULE_PARM_DESC(name, desc)
#else
#define NXFS_FAULT_PARAM(name, var, type, desc)
#endif

/*
 * Device I/O of one mount.
 *
 * The core writes one block or one run after the other and needs an order only
 * at a flush: a commit is its blocks, a flush, the commit slot, a flush. So
 * writes are copied, joined with their neighbours and sent without waiting;
 * nxfs_io_flush() waits for all of them before it flushes the device, and
 * reports the first error since the last one.
 *
 * Requests on their way have no order between them. A read, write or discard
 * of a block that is still being written waits for that write.
 *
 * All calls are made under sbi->lock (or before anybody else knows the mount);
 * only completions run beside them.
 */
#define NXFS_IO_WINDOWS		8
#define NXFS_IO_WINDOW_BLOCKS	32U

/*
 * Blocks read together with a tree node that was asked for: a node that comes
 * next in the tree is often the next on the device. Each is given out once; a
 * second read of the same block goes to the device.
 */
struct nxfs_io_window {
	u64 start;
	u32 valid;			/* one bit for each block */
	unsigned char *buf;		/* NULL: not used yet */
};

/* A tree node read in the background because it will be asked for soon. */
#define NXFS_IO_EARLY		16

struct nxfs_io_early {
	u64 block;
	bool valid;			/* wanted, and nothing has changed it */
	bool sent;			/* @done will be or is complete */
	int error;
	struct page *page;		/* NULL: not used yet */
	struct completion done;
};

struct nxfs_io {
	struct block_device *bdev;
	struct nxfs_io_early early[NXFS_IO_EARLY];
	unsigned int next_early;
	struct nxfs_io_window window[NXFS_IO_WINDOWS];
	unsigned int next_window;
	u64 missed[NXFS_IO_WINDOWS];	/* the last single reads */
	unsigned int next_missed;
	struct bio_set bios;
	struct bio_set sync_bios;	/* of nxfs_io_sync() */
	struct bio *open;		/* collects blocks, not sent yet */

	spinlock_t lock;		/* the fields below */
	struct list_head writes;	/* sent and not complete */
	unsigned int blocks;		/* of these writes */
	u64 sent;			/* number of the last one that was sent */
	int error;			/* the first since the last flush */
	int first_error;		/* the first of all */
	wait_queue_head_t wait;
	unsigned int max_blocks;
};

int nxfs_io_init(struct nxfs_io *io, struct block_device *bdev);
/* Wait for all writes; nxfs_io_init() must have succeeded. */
void nxfs_io_drop(struct nxfs_io *io);
void nxfs_io_exit(struct nxfs_io *io);

int nxfs_io_read(struct nxfs_io *io, u64 start, size_t count, void *buf);
/* One tree node, perhaps with those behind it. */
int nxfs_io_read_node(struct nxfs_io *io, u64 block, void *buf);
/* Start to read a tree node; does not wait, and may do nothing. */
void nxfs_io_read_early(struct nxfs_io *io, u64 block);
int nxfs_io_write(struct nxfs_io *io, u64 start, size_t count,
		  const void *buf, blk_opf_t opf);
int nxfs_io_flush(struct nxfs_io *io);
/* Wait for all writes. An error stays for the next flush. */
void nxfs_io_wait(struct nxfs_io *io);
/*
 * Wait for the writes up to number @sent of @io->sent, but not for later ones. Needs
 * no lock. Returns the first error that any write of this mount had.
 */
int nxfs_io_wait_sent(struct nxfs_io *io, u64 sent);
int nxfs_io_discard(struct nxfs_io *io, u64 start, u64 count);
/* Send what is still being collected. */
void nxfs_io_send(struct nxfs_io *io);
/* Wait until no write of these blocks is on its way. */
void nxfs_io_settle(struct nxfs_io *io, u64 start, u64 count);

#endif
