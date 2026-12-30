/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * Space that was promised and is not used yet. The core knows only what it has
 * been given; a write or a page fault succeeds before that, so the shim keeps
 * count of what is still to come, and admits only what fits.
 *
 * test/space-model.c runs these functions on the host.
 */
#ifndef NXFS_SPACE_H
#define NXFS_SPACE_H

/*
 * Blocks a dirty page is charged for until the core has written it. When a
 * snapshot holds the old tree, a page can take for good: its data block, a copy
 * of the leaf that maps it, a copy of the leaf with the inode, one more leaf if
 * the first one was full, and a block for the first bytes of the file if they
 * stood in the tree. That is five. Upper nodes, checksums and extent items are a
 * small part of a block for each page, unless the tree is very thin: two more
 * blocks are for upper nodes that lead to this page only, and one for the rest.
 * What a commit needs only for a while is in the reserves of the core.
 * The charge is high on purpose: a writer that meets the limit writes its pages
 * back, which replaces the charge by what they really took (nxfs_make_room).
 */
#define NXFS_PAGE_CHARGE		8ULL
/* What one namespace or attribute change may take, with two ACLs of 64 KiB. */
#define NXFS_CALL_CHARGE		80ULL
/*
 * One step of reclaim counts as so many calls. It frees space in the end, but
 * can first take some: tree nodes that a snapshot shares are copied.
 */
#define NXFS_RECLAIM_CALLS		4ULL
/*
 * If there is room for so many, a step may take more at a time. The core
 * bounds it (RECLAIM_BLOCKS_ROOMY in core/src/lib.rs) well below this.
 */
#define NXFS_RECLAIM_CALLS_ROOMY	1024ULL
/* A commit that leaves less does not help to store the times of many files. */
#define NXFS_TIMES_ROOM			(4 * NXFS_CALL_CHARGE)

struct nxfs_space {
	spinlock_t lock;
	u64 room;	/* nxfs_k_room() after the last changing call */
	u64 pages;	/* dirty pages the core has not written, all inodes */
	u64 calls;	/* namespace, attribute changes, reclaim on their way */
};

/* With @s->lock held: @extra more blocks do not fit. */
static inline bool __nxfs_space_short(const struct nxfs_space *s, u64 extra)
{
	return s->pages * NXFS_PAGE_CHARGE + s->calls * NXFS_CALL_CHARGE +
	       extra > s->room;
}

static inline bool nxfs_space_short(struct nxfs_space *s, u64 extra)
{
	bool ret;

	spin_lock(&s->lock);
	ret = __nxfs_space_short(s, extra);
	spin_unlock(&s->lock);
	return ret;
}

/* Promise the space for @n more dirty pages, if it is there for all. */
static inline bool nxfs_space_add_pages(struct nxfs_space *s, u64 n)
{
	bool fits;

	spin_lock(&s->lock);
	fits = !__nxfs_space_short(s, n * NXFS_PAGE_CHARGE);
	if (fits)
		s->pages += n;
	spin_unlock(&s->lock);
	return fits;
}

static inline bool nxfs_space_add_page(struct nxfs_space *s)
{
	return nxfs_space_add_pages(s, 1);
}

/* Pages that will be written in any case: count them, room or not. */
static inline void nxfs_space_force_pages(struct nxfs_space *s, u64 n)
{
	spin_lock(&s->lock);
	s->pages += n;
	spin_unlock(&s->lock);
}

static inline void nxfs_space_drop_pages(struct nxfs_space *s, u64 n)
{
	spin_lock(&s->lock);
	s->pages -= n;
	spin_unlock(&s->lock);
}

/*
 * A call reserves its space whether that is there or not: from now on no page
 * can take it. The call may go on when nxfs_space_call_fits().
 */
static inline void nxfs_space_add_calls(struct nxfs_space *s, u64 n)
{
	spin_lock(&s->lock);
	s->calls += n;
	spin_unlock(&s->lock);
}

/* The same, but only if the space is there. */
static inline bool nxfs_space_try_calls(struct nxfs_space *s, u64 n)
{
	bool fits;

	spin_lock(&s->lock);
	fits = !__nxfs_space_short(s, n * NXFS_CALL_CHARGE);
	if (fits)
		s->calls += n;
	spin_unlock(&s->lock);
	return fits;
}

static inline void nxfs_space_drop_calls(struct nxfs_space *s, u64 n)
{
	spin_lock(&s->lock);
	s->calls -= n;
	spin_unlock(&s->lock);
}

/*
 * No accepted page can lose its space to a call. Without dirty pages the core
 * alone decides: on a full volume it still deletes.
 */
static inline bool nxfs_space_call_fits(struct nxfs_space *s)
{
	bool fits;

	spin_lock(&s->lock);
	fits = !s->pages || !__nxfs_space_short(s, 0);
	spin_unlock(&s->lock);
	return fits;
}

/*
 * The core has taken @pages dirty pages and @calls calls (or they failed) and
 * has @room left. One step, so that nobody sees one without the other.
 */
static inline void nxfs_space_settle(struct nxfs_space *s, u64 room, u64 pages,
				     u64 calls)
{
	spin_lock(&s->lock);
	s->room = room;
	s->pages -= pages;
	s->calls -= calls;
	spin_unlock(&s->lock);
}

static inline u64 nxfs_space_pages(struct nxfs_space *s)
{
	u64 pages;

	spin_lock(&s->lock);
	pages = s->pages;
	spin_unlock(&s->lock);
	return pages;
}

#endif
