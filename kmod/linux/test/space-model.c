/* SPDX-License-Identifier: GPL-2.0-only */
/* Copyright (C) 2026 Vishal Bagade */
/*
 * The space accounting of nxfs.ko (shim/nxfs_space.h) on the host, with many
 * threads and a core that always takes the worst case: eight blocks for a
 * dirty page, NXFS_CALL_CHARGE for a call, and for a step of reclaim all that
 * it reserves, if it does not free something. Volumes are filled until nothing
 * fits. No accepted page may find the core without space.
 *
 *   space-model [check-only]
 *
 * check-only looks for room before a call and reserves nothing, and reclaims
 * whenever it likes, as an older version did; the program must then find a page without
 * space.
 */
#include <pthread.h>
#include <sched.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint64_t u64;
typedef pthread_mutex_t spinlock_t;
#define spin_lock(l) pthread_mutex_lock(l)
#define spin_unlock(l) pthread_mutex_unlock(l)
#include "../shim/nxfs_space.h"

#define THREADS 12

static struct nxfs_space space = { .lock = PTHREAD_MUTEX_INITIALIZER };
static bool check_only;

/* The core: one lock, one number. */
static pthread_mutex_t core = PTHREAD_MUTEX_INITIALIZER;
static u64 left;
static u64 broken, pages_done, calls_done, calls_refused, reclaims;
static int deleted;	/* files that wait for reclaim */

/* Dirty pages that nobody writes yet. */
static pthread_mutex_t dirty_lock = PTHREAD_MUTEX_INITIALIZER;
static u64 dirty;

static void write_back(u64 most)
{
	u64 n;

	pthread_mutex_lock(&dirty_lock);
	n = dirty < most ? dirty : most;
	dirty -= n;
	pthread_mutex_unlock(&dirty_lock);
	pthread_mutex_lock(&core);
	if (left < n * NXFS_PAGE_CHARGE) {
		broken++;
		left = 0;
	} else {
		left -= n * NXFS_PAGE_CHARGE;
	}
	pages_done += n;
	nxfs_space_settle(&space, left, n, 0);
	pthread_mutex_unlock(&core);
}

/* nxfs_reclaim_step() */
static void reclaim(unsigned int *seed)
{
	pthread_mutex_lock(&core);
	nxfs_space_settle(&space, left, 0, 0);
	if (!check_only)
		nxfs_space_add_calls(&space, NXFS_RECLAIM_CALLS);
	if (deleted && (check_only || nxfs_space_call_fits(&space))) {
		u64 takes = NXFS_RECLAIM_CALLS * NXFS_CALL_CHARGE;

		sched_yield();	/* pages come in while it works */
		if (rand_r(seed) % 3 == 0)
			left += takes;
		else
			left -= takes < left ? takes : left;
		deleted--;
		reclaims++;
	}
	nxfs_space_settle(&space, left, 0,
			  check_only ? 0 : NXFS_RECLAIM_CALLS);
	pthread_mutex_unlock(&core);
}

static bool one_page(void)
{
	int round;

	for (round = 0; !nxfs_space_add_page(&space); round++) {
		if (round == 3)
			return false;
		write_back(~0ULL);
	}
	pthread_mutex_lock(&dirty_lock);
	dirty++;
	pthread_mutex_unlock(&dirty_lock);
	return true;
}

static bool one_call(void)
{
	bool ok;

	if (check_only) {
		while (nxfs_space_pages(&space) &&
		       nxfs_space_short(&space, NXFS_CALL_CHARGE))
			write_back(~0ULL);
	} else {
		nxfs_space_add_calls(&space, 1);
		while (!nxfs_space_call_fits(&space))
			write_back(~0ULL);
	}
	sched_yield();	/* the way to the worker */
	pthread_mutex_lock(&core);
	ok = left >= NXFS_CALL_CHARGE;
	if (ok) {
		left -= NXFS_CALL_CHARGE;
		calls_done++;
	} else {
		calls_refused++;
	}
	nxfs_space_settle(&space, left, 0, !check_only);
	pthread_mutex_unlock(&core);
	return ok;
}

static void *thread(void *arg)
{
	unsigned int seed = (unsigned int)(uintptr_t)arg;
	int full = 0;

	while (full < 5) {
		unsigned int r = rand_r(&seed) % 16;

		if (r < 13)
			full += !one_page();
		else if (r < 15)
			full += !one_call();
		else if (rand_r(&seed) % 2)
			write_back(rand_r(&seed) % 64);
		else
			reclaim(&seed);
	}
	return NULL;
}

int main(int argc, char **argv)
{
	unsigned int round, i;

	check_only = argc > 1 && !strcmp(argv[1], "check-only");
	for (round = 1; round <= 400; round++) {
		pthread_t t[THREADS];

		left = 200 + round * 97 % 5000;
		deleted = round % 30;
		nxfs_space_settle(&space, left, 0, 0);
		for (i = 0; i < THREADS; i++)
			if (pthread_create(&t[i], NULL, thread,
					   (void *)(uintptr_t)(round * 100 + i)))
				return 2;
		for (i = 0; i < THREADS; i++)
			pthread_join(t[i], NULL);
		write_back(~0ULL);
		if (space.pages || space.calls || dirty) {
			printf("FAIL: round %u leaves %llu pages, %llu calls\n",
			       round, (unsigned long long)space.pages,
			       (unsigned long long)space.calls);
			return 1;
		}
	}
	printf("%s: %llu pages, %llu calls, %llu refused, %llu reclaims, %llu broken promises\n",
	       broken ? "FAIL" : "SPACE-MODEL-OK",
	       (unsigned long long)pages_done, (unsigned long long)calls_done,
	       (unsigned long long)calls_refused, (unsigned long long)reclaims,
	       (unsigned long long)broken);
	return broken ? 1 : 0;
}
