// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

#include <linux/highmem.h>
#include <linux/kernel.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/sizes.h>

#include "nxfs_kmod.h"
#include "nxfs_io.h"

/* One page holds one block. */
static_assert(PAGE_SIZE == NXFS_K_BLOCK_SIZE);
#define NXFS_IO_SECTORS		(NXFS_K_BLOCK_SIZE / SECTOR_SIZE)
/* Most memory that copies of blocks on their way to the device may take. */
#define NXFS_IO_MAX_BYTES	SZ_32M

/* Test only: the Nth write that completes from now on has failed (0 = off). */
static unsigned int nxfs_fail_bio_after;
NXFS_FAULT_PARAM(fail_bio_after, nxfs_fail_bio_after, uint,
		 "Test hook: complete the Nth device write with -EIO (0 = off)");

/* Test only: every Nth copy of a block finds no memory (0 = off). */
static unsigned int nxfs_fail_copy_every;
NXFS_FAULT_PARAM(fail_copy_every, nxfs_fail_copy_every, uint,
		 "Test hook: no memory for every Nth copy of a block to write (0 = off)");

struct nxfs_write {
	struct list_head list;
	struct nxfs_io *io;
	u64 start;
	u64 number;
	unsigned int count;
	struct bio bio;		/* must be the last member */
};

static struct nxfs_write *nxfs_write_of(struct bio *bio)
{
	return container_of(bio, struct nxfs_write, bio);
}

int nxfs_io_init(struct nxfs_io *io, struct block_device *bdev)
{
	int ret;

	memset(io->window, 0, sizeof(io->window));
	memset(io->missed, 0, sizeof(io->missed));
	memset(io->early, 0, sizeof(io->early));
	io->next_early = 0;
	io->next_window = 0;
	io->next_missed = 0;
	io->bdev = bdev;
	io->open = NULL;
	spin_lock_init(&io->lock);
	INIT_LIST_HEAD(&io->writes);
	io->blocks = 0;
	io->sent = 0;
	io->error = 0;
	io->first_error = 0;
	init_waitqueue_head(&io->wait);
	io->max_blocks = clamp_t(unsigned long, totalram_pages() / 64,
				 BIO_MAX_VECS, NXFS_IO_MAX_BYTES / PAGE_SIZE);
	/* Two: one may collect blocks while the other is on its way. */
	ret = bioset_init(&io->bios, 2, offsetof(struct nxfs_write, bio),
			  BIOSET_NEED_BVECS);
	if (ret)
		return ret;
	/*
	 * Two again: nxfs_io_sync() holds one while it takes the next. From
	 * the pool that all share, tasks that do so can wait for each other.
	 */
	ret = bioset_init(&io->sync_bios, 2, 0, BIOSET_NEED_BVECS);
	if (ret)
		bioset_exit(&io->bios);
	return ret;
}

static bool nxfs_io_idle(struct nxfs_io *io)
{
	bool idle;

	spin_lock_irq(&io->lock);
	idle = list_empty(&io->writes);
	spin_unlock_irq(&io->lock);
	return idle;
}

void nxfs_io_wait(struct nxfs_io *io)
{
	nxfs_io_send(io);
	wait_event(io->wait, nxfs_io_idle(io));
}

static bool nxfs_io_is_past(struct nxfs_io *io, u64 sent)
{
	struct nxfs_write *w;
	bool past;

	/* The list is in the order of the numbers. */
	spin_lock_irq(&io->lock);
	w = list_first_entry_or_null(&io->writes, struct nxfs_write, list);
	past = !w || w->number > sent;
	spin_unlock_irq(&io->lock);
	return past;
}

int nxfs_io_wait_sent(struct nxfs_io *io, u64 sent)
{
	wait_event(io->wait, nxfs_io_is_past(io, sent));
	return READ_ONCE(io->first_error);
}

/* Forget the writes that are not on their way yet: their commit has failed. */
void nxfs_io_drop(struct nxfs_io *io)
{
	struct bio *bio = io->open;
	struct bvec_iter_all iter;
	struct bio_vec *bv;

	if (!bio)
		return;
	io->open = NULL;
	bio_for_each_segment_all(bv, bio, iter)
		__free_page(bv->bv_page);
	bio_put(bio);
}

void nxfs_io_exit(struct nxfs_io *io)
{
	unsigned int i;

	nxfs_io_wait(io);
	bioset_exit(&io->bios);
	bioset_exit(&io->sync_bios);
	for (i = 0; i < NXFS_IO_WINDOWS; i++)
		kvfree(io->window[i].buf);
	for (i = 0; i < NXFS_IO_EARLY; i++) {
		if (io->early[i].sent)
			wait_for_completion(&io->early[i].done);
		if (io->early[i].page)
			__free_page(io->early[i].page);
	}
}

static void nxfs_write_end_io(struct bio *bio)
{
	struct nxfs_write *w = nxfs_write_of(bio);
	struct nxfs_io *io = w->io;
	int error = blk_status_to_errno(bio->bi_status);
	struct bvec_iter_all iter;
	struct bio_vec *bv;
	unsigned long flags;

	bio_for_each_segment_all(bv, bio, iter)
		__free_page(bv->bv_page);
	/*
	 * bio_put() needs the bio_set, which goes away when the last write is
	 * done: the list says so only after it.
	 */
	spin_lock_irqsave(&io->lock, flags);
	list_del(&w->list);
	io->blocks -= w->count;
	if (unlikely(READ_ONCE(nxfs_fail_bio_after)) &&
	    !--nxfs_fail_bio_after)
		error = -EIO;
	if (error && !io->error)
		io->error = error;
	if (error && !io->first_error)
		WRITE_ONCE(io->first_error, error);
	bio_put(bio);
	wake_up(&io->wait);
	spin_unlock_irqrestore(&io->lock, flags);
}

void nxfs_io_send(struct nxfs_io *io)
{
	struct bio *bio = io->open;
	struct nxfs_write *w;

	if (!bio)
		return;
	io->open = NULL;
	w = nxfs_write_of(bio);
	spin_lock_irq(&io->lock);
	w->number = ++io->sent;
	list_add_tail(&w->list, &io->writes);
	io->blocks += w->count;
	spin_unlock_irq(&io->lock);
	submit_bio(bio);
}

static bool nxfs_overlap(const struct nxfs_write *w, u64 start, u64 count)
{
	return start < w->start + w->count && w->start < start + count;
}

static bool nxfs_io_clear_of(struct nxfs_io *io, u64 start, u64 count)
{
	struct nxfs_write *w;
	bool clear = true;

	spin_lock_irq(&io->lock);
	list_for_each_entry(w, &io->writes, list) {
		if (nxfs_overlap(w, start, count)) {
			clear = false;
			break;
		}
	}
	spin_unlock_irq(&io->lock);
	return clear;
}

void nxfs_io_settle(struct nxfs_io *io, u64 start, u64 count)
{
	if (io->open && nxfs_overlap(nxfs_write_of(io->open), start, count))
		nxfs_io_send(io);
	wait_event(io->wait, nxfs_io_clear_of(io, start, count));
}

static bool nxfs_io_has_room(struct nxfs_io *io)
{
	bool room;

	spin_lock_irq(&io->lock);
	room = io->blocks < io->max_blocks;
	spin_unlock_irq(&io->lock);
	return room;
}

/* Transfer @count blocks at @buf (kmalloc or vmalloc memory) and wait. */
static int nxfs_io_sync(struct nxfs_io *io, u64 start, size_t count,
			const void *buf, blk_opf_t opf)
{
	const unsigned char *at = buf;
	struct blk_plug plug;
	struct bio *bio = NULL;
	int ret = 0;

	blk_start_plug(&plug);
	while (count) {
		const unsigned char *end;
		unsigned int pages;
		size_t blocks;
		struct bio *next;

		blocks = min_t(size_t, count,
			       (BIO_MAX_VECS * PAGE_SIZE - offset_in_page(at)) /
			       NXFS_K_BLOCK_SIZE);
		end = at + blocks * NXFS_K_BLOCK_SIZE;
		pages = DIV_ROUND_UP(offset_in_page(at) + (end - at), PAGE_SIZE);
		next = bio_alloc_bioset(io->bdev, pages, opf, GFP_NOFS,
					&io->sync_bios);
		next->bi_iter.bi_sector = (sector_t)start * NXFS_IO_SECTORS;
		start += blocks;
		count -= blocks;
		while (at < end) {
			unsigned int off = offset_in_page(at);
			unsigned int take = min_t(size_t, PAGE_SIZE - off,
						  end - at);
			struct page *page = is_vmalloc_addr(at) ?
				vmalloc_to_page(at) : virt_to_page(at);

			__bio_add_page(next, page, take, off);
			at += take;
		}
		/* Send the parts together; the last one waits for all. */
		if (bio) {
			bio_chain(bio, next);
			submit_bio(bio);
		}
		bio = next;
	}
	blk_finish_plug(&plug);
	if (bio) {
		ret = submit_bio_wait(bio);
		bio_put(bio);
	}
	return ret;
}

static bool nxfs_io_valid(u64 start, u64 count)
{
	return start <= (U64_MAX >> 3) && count <= (U64_MAX >> 3) - start;
}

int nxfs_io_read(struct nxfs_io *io, u64 start, size_t count, void *buf)
{
	if (!count)
		return 0;
	if (!buf)
		return -EINVAL;
	if (!nxfs_io_valid(start, count))
		return -EIO;
	nxfs_io_settle(io, start, count);
	return nxfs_io_sync(io, start, count, buf, REQ_OP_READ);
}

/* These blocks change: forget what was read before. */
static void nxfs_io_forget(struct nxfs_io *io, u64 start, u64 count)
{
	unsigned int i;

	for (i = 0; i < NXFS_IO_WINDOWS; i++) {
		struct nxfs_io_window *w = &io->window[i];

		if (w->valid && start < w->start + NXFS_IO_WINDOW_BLOCKS &&
		    w->start < start + count)
			w->valid = 0;
	}
	for (i = 0; i < NXFS_IO_EARLY; i++) {
		struct nxfs_io_early *e = &io->early[i];

		if (e->valid && e->block >= start && e->block - start < count)
			e->valid = false;
	}
}

static void nxfs_early_end_io(struct bio *bio)
{
	struct nxfs_io_early *e = bio->bi_private;

	e->error = blk_status_to_errno(bio->bi_status);
	bio_put(bio);
	complete_all(&e->done);
}

void nxfs_io_read_early(struct nxfs_io *io, u64 block)
{
	struct nxfs_io_early *e;
	struct bio *bio;
	unsigned int i;

	if (block >= bdev_nr_sectors(io->bdev) / NXFS_IO_SECTORS)
		return;
	for (i = 0; i < NXFS_IO_EARLY; i++)
		if (io->early[i].valid && io->early[i].block == block)
			return;
	/* A block that is still being written is not worth a wait. */
	if ((io->open && nxfs_overlap(nxfs_write_of(io->open), block, 1)) ||
	    !nxfs_io_clear_of(io, block, 1))
		return;
	e = &io->early[io->next_early];
	if (e->sent && !completion_done(&e->done))
		return;
	if (!e->page)
		e->page = alloc_page(GFP_NOWAIT | __GFP_NOWARN);
	if (!e->page)
		return;
	bio = bio_alloc(io->bdev, 1, REQ_OP_READ | REQ_META | REQ_RAHEAD,
			GFP_NOWAIT | __GFP_NOWARN);
	if (!bio)
		return;
	io->next_early = (io->next_early + 1) % NXFS_IO_EARLY;
	bio->bi_iter.bi_sector = (sector_t)block * NXFS_IO_SECTORS;
	bio->bi_end_io = nxfs_early_end_io;
	bio->bi_private = e;
	__bio_add_page(bio, e->page, PAGE_SIZE, 0);
	e->block = block;
	e->valid = true;
	e->sent = true;
	init_completion(&e->done);
	submit_bio(bio);
}

static bool nxfs_io_from_early(struct nxfs_io *io, u64 block, void *buf)
{
	unsigned int i;

	for (i = 0; i < NXFS_IO_EARLY; i++) {
		struct nxfs_io_early *e = &io->early[i];

		if (!e->valid || e->block != block)
			continue;
		e->valid = false;
		wait_for_completion(&e->done);
		if (e->error)
			return false;
		memcpy(buf, page_address(e->page), NXFS_K_BLOCK_SIZE);
		return true;
	}
	return false;
}

static bool nxfs_io_from_window(struct nxfs_io *io, u64 block, void *buf)
{
	unsigned int i;

	for (i = 0; i < NXFS_IO_WINDOWS; i++) {
		struct nxfs_io_window *w = &io->window[i];
		u64 at = block - w->start;

		if (block < w->start || at >= NXFS_IO_WINDOW_BLOCKS ||
		    !(w->valid & BIT(at)))
			continue;
		memcpy(buf, w->buf + at * NXFS_K_BLOCK_SIZE, NXFS_K_BLOCK_SIZE);
		w->valid &= ~BIT(at);
		return true;
	}
	return false;
}

/* Was a block shortly before this one read not long ago? */
static bool nxfs_io_goes_on(struct nxfs_io *io, u64 block)
{
	bool found = false;
	unsigned int i;

	for (i = 0; i < NXFS_IO_WINDOWS; i++) {
		u64 last = io->missed[i];

		if (last && block > last &&
		    block - last <= NXFS_IO_WINDOW_BLOCKS)
			found = true;
	}
	io->missed[io->next_missed] = block;
	io->next_missed = (io->next_missed + 1) % NXFS_IO_WINDOWS;
	return found;
}

int nxfs_io_read_node(struct nxfs_io *io, u64 block, void *buf)
{
	struct nxfs_io_window *w;

	if (nxfs_io_from_window(io, block, buf) ||
	    nxfs_io_from_early(io, block, buf))
		return 0;
	if (!nxfs_io_goes_on(io, block) ||
	    block + NXFS_IO_WINDOW_BLOCKS >
	    bdev_nr_sectors(io->bdev) / NXFS_IO_SECTORS)
		goto single;
	w = &io->window[io->next_window];
	if (!w->buf)
		w->buf = kvmalloc(NXFS_IO_WINDOW_BLOCKS * NXFS_K_BLOCK_SIZE,
				  GFP_NOFS | __GFP_NOWARN | __GFP_NORETRY);
	if (!w->buf)
		goto single;
	io->next_window = (io->next_window + 1) % NXFS_IO_WINDOWS;
	w->valid = 0;
	/* An error may be in a block that nobody wants. */
	if (nxfs_io_read(io, block, NXFS_IO_WINDOW_BLOCKS, w->buf))
		goto single;
	w->start = block;
	w->valid = GENMASK(NXFS_IO_WINDOW_BLOCKS - 1, 0);
	/* The next miss right behind this window goes on, too. */
	io->missed[(io->next_missed + NXFS_IO_WINDOWS - 1) % NXFS_IO_WINDOWS] =
		block + NXFS_IO_WINDOW_BLOCKS - 1;
	if (nxfs_io_from_window(io, block, buf))
		return 0;
single:
	return nxfs_io_read(io, block, 1, buf);
}

/* Start a new collection at @block. */
static void nxfs_io_open(struct nxfs_io *io, u64 block, blk_opf_t opf)
{
	struct nxfs_write *w;
	struct bio *bio;

	wait_event(io->wait, nxfs_io_has_room(io));
	/* Cannot fail: the bios of the set are all on their way. */
	bio = bio_alloc_bioset(io->bdev, BIO_MAX_VECS, opf, GFP_NOFS, &io->bios);
	bio->bi_iter.bi_sector = (sector_t)block * NXFS_IO_SECTORS;
	bio->bi_end_io = nxfs_write_end_io;
	w = nxfs_write_of(bio);
	w->io = io;
	w->start = block;
	w->count = 0;
	io->open = bio;
}

static struct page *nxfs_io_copy_page(void)
{
	unsigned int every = READ_ONCE(nxfs_fail_copy_every);
	static atomic_t copies;

	if (unlikely(every) && !(atomic_inc_return(&copies) % every))
		return NULL;
	return alloc_page(GFP_NOFS | __GFP_NOWARN | __GFP_NORETRY);
}

int nxfs_io_write(struct nxfs_io *io, u64 start, size_t count,
		  const void *buf, blk_opf_t opf)
{
	const unsigned char *at = buf;

	if (!count)
		return 0;
	if (!buf)
		return -EINVAL;
	if (!nxfs_io_valid(start, count))
		return -EIO;
	nxfs_io_forget(io, start, count);
	nxfs_io_settle(io, start, count);
	for (; count; count--, start++, at += NXFS_K_BLOCK_SIZE) {
		struct nxfs_write *w;
		struct page *page;

		page = nxfs_io_copy_page();
		if (!page) {
			/*
			 * Memory is short: give back what is on its way, and
			 * write from the caller's.
			 */
			nxfs_io_wait(io);
			return nxfs_io_sync(io, start, count, at, opf);
		}
		w = io->open ? nxfs_write_of(io->open) : NULL;
		if (w && (w->start + w->count != start ||
			  w->count == BIO_MAX_VECS || w->bio.bi_opf != opf))
			nxfs_io_send(io);
		if (!io->open)
			nxfs_io_open(io, start, opf);
		w = nxfs_write_of(io->open);
		memcpy_to_page(page, 0, at, NXFS_K_BLOCK_SIZE);
		__bio_add_page(io->open, page, PAGE_SIZE, 0);
		w->count++;
	}
	return 0;
}

int nxfs_io_flush(struct nxfs_io *io)
{
	int error;

	nxfs_io_wait(io);
	spin_lock_irq(&io->lock);
	error = io->error;
	io->error = 0;
	spin_unlock_irq(&io->lock);
	return error ? error : blkdev_issue_flush(io->bdev);
}

int nxfs_io_discard(struct nxfs_io *io, u64 start, u64 count)
{
	if (!nxfs_io_valid(start, count))
		return -EIO;
	nxfs_io_forget(io, start, count);
	nxfs_io_settle(io, start, count);
	return blkdev_issue_discard(io->bdev, (sector_t)start * NXFS_IO_SECTORS,
				    (sector_t)count * NXFS_IO_SECTORS, GFP_NOFS);
}
