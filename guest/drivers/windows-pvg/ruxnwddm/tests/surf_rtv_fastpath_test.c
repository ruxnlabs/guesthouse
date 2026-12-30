// SPDX-License-Identifier: MIT
//
// Host C11 unit and concurrency stress test for the lock-free seqlocked
// swapchain RTV bounds fast-path (umd12_surf_rtv.h).
// From ruxnwddm, run:
//   cc -std=c11 -O2 -Wall -Wextra -Werror -pthread tests/surf_rtv_fastpath_test.c -o /tmp/surf-rtv-test && /tmp/surf-rtv-test

#include <assert.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../umd12_surf_rtv.h"

#define TEST_RTV_MAX	32

struct test_rtv_table {
	pthread_mutex_t lock;
	struct umd12_surf_rtv_bounds bounds;
	uintptr_t ptrs[TEST_RTV_MAX];
	uint64_t tokens[TEST_RTV_MAX];
	uint32_t count;
	uint32_t inc;
};

static void table_publish_locked(struct test_rtv_table *t)
{
	uintptr_t min_p = 0, max_p = 0;

	if (t->count > 0) {
		min_p = max_p = t->ptrs[0];
		for (uint32_t i = 1; i < t->count; i++) {
			if (t->ptrs[i] < min_p)
				min_p = t->ptrs[i];
			if (t->ptrs[i] > max_p)
				max_p = t->ptrs[i];
		}
	}
	umd12_surf_rtv_bounds_publish(&t->bounds, t->count, min_p, max_p, t->inc);
}

static void table_set(struct test_rtv_table *t, uintptr_t ptr, uint64_t token)
{
	if (!token) {
		struct umd12_surf_rtv_snap snap;

		umd12_surf_rtv_bounds_read(&t->bounds, &snap);
		if (!umd12_surf_rtv_may_hit(&snap, ptr))
			return;
	}
	pthread_mutex_lock(&t->lock);
	for (uint32_t i = 0; i < t->count; i++) {
		if (t->ptrs[i] == ptr) {
			if (token) {
				t->tokens[i] = token;
			} else {
				t->ptrs[i] = t->ptrs[--t->count];
				t->tokens[i] = t->tokens[t->count];
				table_publish_locked(t);
			}
			pthread_mutex_unlock(&t->lock);
			return;
		}
	}
	if (token && t->count < TEST_RTV_MAX) {
		t->ptrs[t->count] = ptr;
		t->tokens[t->count] = token;
		t->count++;
		table_publish_locked(t);
	}
	pthread_mutex_unlock(&t->lock);
}

static void test_single_thread_bounds_and_ranges(void)
{
	struct test_rtv_table t;
	struct umd12_surf_rtv_snap snap;
	uintptr_t last = 0;
	int overflow = 0;

	memset(&t, 0, sizeof(t));
	pthread_mutex_init(&t.lock, NULL);
	t.inc = 32u;

	// Empty table: zero-initialized seqlock returns empty snapshot immediately.
	umd12_surf_rtv_bounds_read(&t.bounds, &snap);
	assert(snap.count == 0 && snap.min_ptr == 0 && snap.max_ptr == 0);
	assert(!umd12_surf_rtv_may_hit(&snap, 0x10000u));
	assert(!umd12_surf_rtv_range_may_hit(&snap, 0x10000u, 8u, 32u, &last, &overflow));
	assert(!overflow);

	// Clearing non-existent entry takes lock-free miss path cleanly.
	table_set(&t, 0x10000u, 0u);
	assert(t.bounds.seq == 0u);

	// Insert single swapchain RTV.
	table_set(&t, 0x10000u, 101u);
	umd12_surf_rtv_bounds_read(&t.bounds, &snap);
	assert(snap.count == 1u && snap.min_ptr == 0x10000u && snap.max_ptr == 0x10000u && snap.rtv_inc == 32u);
	assert(!umd12_surf_rtv_may_hit(&snap, 0x0ffe0u));
	assert(umd12_surf_rtv_may_hit(&snap, 0x10000u));
	assert(!umd12_surf_rtv_may_hit(&snap, 0x10020u));

	// Insert more swapchain RTVs across two heaps.
	table_set(&t, 0x10020u, 102u);
	table_set(&t, 0x10040u, 103u);
	table_set(&t, 0x20000u, 201u);
	umd12_surf_rtv_bounds_read(&t.bounds, &snap);
	assert(snap.count == 4u && snap.min_ptr == 0x10000u && snap.max_ptr == 0x20000u);

	// Updating token in place does not break bounds.
	table_set(&t, 0x10020u, 199u);
	umd12_surf_rtv_bounds_read(&t.bounds, &snap);
	assert(snap.count == 4u && snap.min_ptr == 0x10000u && snap.max_ptr == 0x20000u);

	// Removing upper outlier shrinks max_ptr tightly.
	table_set(&t, 0x20000u, 0u);
	umd12_surf_rtv_bounds_read(&t.bounds, &snap);
	assert(snap.count == 3u && snap.min_ptr == 0x10000u && snap.max_ptr == 0x10040u);
	assert(!umd12_surf_rtv_may_hit(&snap, 0x20000u));
	assert(umd12_surf_rtv_may_hit(&snap, 0x10040u));

	// Range checks: disjoint below, touching min, straddling, touching max, disjoint above.
	assert(!umd12_surf_rtv_range_may_hit(&snap, 0x0f000u, 8u, 32u, &last, &overflow));
	assert(last == 0x0f000u + 7u * 32u && !overflow);

	assert(umd12_surf_rtv_range_may_hit(&snap, 0x0ffa0u, 4u, 32u, &last, &overflow));
	assert(last == 0x10000u && !overflow);

	assert(umd12_surf_rtv_range_may_hit(&snap, 0x0ff00u, 32u, 32u, &last, &overflow));
	assert(!overflow);

	assert(umd12_surf_rtv_range_may_hit(&snap, 0x10040u, 4u, 32u, &last, &overflow));
	assert(last == 0x100a0u && !overflow);

	assert(!umd12_surf_rtv_range_may_hit(&snap, 0x10060u, 16u, 32u, &last, &overflow));
	assert(!overflow);

	// Count == 0 or count == 1 edge cases.
	assert(!umd12_surf_rtv_range_may_hit(&snap, 0x10000u, 0u, 32u, &last, &overflow));
	assert(umd12_surf_rtv_range_may_hit(&snap, 0x10020u, 1u, 0u, &last, &overflow));
	assert(last == 0x10020u && !overflow);
	assert(!umd12_surf_rtv_range_may_hit(&snap, 0x10060u, 1u, 0u, &last, &overflow));

	// Address overflow falls back conservatively (returns 1, overflow == 1).
	assert(umd12_surf_rtv_range_may_hit(&snap, (~(uintptr_t)0) - 16u, 2u, 32u, &last, &overflow));
	assert(overflow == 1);

	// Remove remaining entries -> empty again.
	table_set(&t, 0x10000u, 0u);
	table_set(&t, 0x10020u, 0u);
	table_set(&t, 0x10040u, 0u);
	umd12_surf_rtv_bounds_read(&t.bounds, &snap);
	assert(snap.count == 0u && snap.min_ptr == 0u && snap.max_ptr == 0u);
	assert(!umd12_surf_rtv_may_hit(&snap, 0x10000u));

	pthread_mutex_destroy(&t.lock);
}

struct stress_ctx {
	struct test_rtv_table table;
	volatile int stop;
	uint64_t reads[4];
};

#define SENTINEL_PTR	((uintptr_t)0x00400000u)
#define LOW_MISS_PTR	((uintptr_t)0x00001000u)
#define HIGH_MISS_PTR	((uintptr_t)0x00f00000u)

static void *sentinel_reader(void *arg)
{
	struct stress_ctx *ctx = arg;
	uint64_t n = 0;

	while (!__atomic_load_n(&ctx->stop, __ATOMIC_ACQUIRE)) {
		struct umd12_surf_rtv_snap snap;

		umd12_surf_rtv_bounds_read(&ctx->table.bounds, &snap);
		assert(snap.count >= 1u && snap.count <= TEST_RTV_MAX);
		assert(snap.rtv_inc == 32u);
		assert(snap.min_ptr > LOW_MISS_PTR && snap.min_ptr <= SENTINEL_PTR);
		assert(snap.max_ptr >= SENTINEL_PTR && snap.max_ptr < HIGH_MISS_PTR);
		assert(umd12_surf_rtv_may_hit(&snap, SENTINEL_PTR) == 1);
		assert(umd12_surf_rtv_may_hit(&snap, LOW_MISS_PTR) == 0);
		assert(umd12_surf_rtv_may_hit(&snap, HIGH_MISS_PTR) == 0);
		n++;
	}
	return (void *)(uintptr_t)n;
}

static void test_concurrent_sentinel_stress(void)
{
	struct stress_ctx ctx;
	pthread_t readers[4];

	memset(&ctx, 0, sizeof(ctx));
	pthread_mutex_init(&ctx.table.lock, NULL);
	ctx.table.inc = 32u;
	table_set(&ctx.table, SENTINEL_PTR, 999u);

	for (int i = 0; i < 4; i++)
		assert(pthread_create(&readers[i], NULL, sentinel_reader, &ctx) == 0);

	for (uint32_t iter = 0; iter < 150000u; iter++) {
		uintptr_t lo = (uintptr_t)0x00100000u + (uintptr_t)((iter & 63u) * 32u);
		uintptr_t hi = (uintptr_t)0x00500000u + (uintptr_t)((iter & 63u) * 32u);

		table_set(&ctx.table, lo, iter + 1u);
		table_set(&ctx.table, hi, iter + 2u);
		table_set(&ctx.table, lo, 0u);
		table_set(&ctx.table, hi, 0u);
	}
	__atomic_store_n(&ctx.stop, 1, __ATOMIC_RELEASE);

	uint64_t total_reads = 0;
	for (int i = 0; i < 4; i++) {
		void *ret = NULL;

		assert(pthread_join(readers[i], &ret) == 0);
		total_reads += (uint64_t)(uintptr_t)ret;
	}
	assert(total_reads > 0);
	pthread_mutex_destroy(&ctx.table.lock);
}

static void *toggle_reader(void *arg)
{
	struct stress_ctx *ctx = arg;
	uint64_t n = 0;

	while (!__atomic_load_n(&ctx->stop, __ATOMIC_ACQUIRE)) {
		struct umd12_surf_rtv_snap snap;

		umd12_surf_rtv_bounds_read(&ctx->table.bounds, &snap);
		// Snapshot must be strictly empty or strictly populated, never torn.
		if (snap.count == 0u) {
			assert(snap.min_ptr == 0u && snap.max_ptr == 0u && snap.rtv_inc == 64u);
		} else {
			assert(snap.count == 3u && snap.min_ptr == 0x200000u &&
			       snap.max_ptr == 0x200080u && snap.rtv_inc == 64u);
		}
		n++;
	}
	return (void *)(uintptr_t)n;
}

static void test_concurrent_empty_toggle(void)
{
	struct stress_ctx ctx;
	pthread_t readers[4];

	memset(&ctx, 0, sizeof(ctx));
	pthread_mutex_init(&ctx.table.lock, NULL);
	ctx.table.inc = 64u;
	umd12_surf_rtv_bounds_publish(&ctx.table.bounds, 0u, 0u, 0u, 64u);

	for (int i = 0; i < 4; i++)
		assert(pthread_create(&readers[i], NULL, toggle_reader, &ctx) == 0);

	for (uint32_t iter = 0; iter < 200000u; iter++) {
		if (iter & 1u)
			umd12_surf_rtv_bounds_publish(&ctx.table.bounds, 3u, 0x200000u, 0x200080u, 64u);
		else
			umd12_surf_rtv_bounds_publish(&ctx.table.bounds, 0u, 0u, 0u, 64u);
	}
	__atomic_store_n(&ctx.stop, 1, __ATOMIC_RELEASE);

	for (int i = 0; i < 4; i++)
		assert(pthread_join(readers[i], NULL) == 0);
	pthread_mutex_destroy(&ctx.table.lock);
}

int main(void)
{
	test_single_thread_bounds_and_ranges();
	test_concurrent_sentinel_stress();
	test_concurrent_empty_toggle();
	printf("surf_rtv_fastpath_test: PASS\n");
	return 0;
}
