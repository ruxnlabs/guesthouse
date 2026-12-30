// SPDX-License-Identifier: MIT
//
// Host C11 unit and concurrency test for async multi-queue D3D12 fence
// signaling, waits, exact GPU-signalled ring tracking, mixed async/sync
// CPU-wait fallback, cross-device gating, and present ordering
// (umd12_fence_ops.h).
// From ruxnwddm, run:
//   cc -std=c11 -O2 -Wall -Wextra -Werror -pthread tests/async_fence_test.c -o /tmp/async-fence-test && /tmp/async-fence-test

#include <assert.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../umd12_fence_ops.h"

struct mock_inner_fence {
	uint64_t completed;
	uint64_t last_gpu_signal;
	uint32_t gpu_signals;
	uint32_t gpu_waits;
	uint32_t cpu_waits;
	int fail_signal;
	int fail_wait;
	int fail_cpu_wait;
};

struct mock_fence {
	uintptr_t dev;
	struct mock_inner_fence *inner;
	uint64_t inner_values[UMD12_FENCE_RING_SIZE];
	uint32_t inner_value_head;
	uint32_t inner_value_count;
	uint64_t inner_min_signalled;
	uint64_t inner_evicted_max;
	volatile int64_t inner_signalled;
	uint64_t last_value;
	int fail_create;
};

struct mock_queue {
	uintptr_t dev;
	int async_on;
	int unmarked_wait;
	int mark_fails;
	uint32_t drains;
	uint32_t marks;
	uint32_t gpu_signals;
	uint32_t gpu_waits;
	uint32_t cpu_waits;
};

static struct mock_inner_fence fence_pool[16];
static uint32_t fence_pool_used;

static struct mock_inner_fence *mock_ensure_inner(struct mock_fence *f)
{
	if (!f)
		return NULL;
	if (f->inner)
		return f->inner;
	if (f->fail_create || fence_pool_used >= 16u)
		return NULL;
	f->inner = &fence_pool[fence_pool_used++];
	memset(f->inner, 0, sizeof(*f->inner));
	return f->inner;
}

static int mock_async_mark(struct mock_queue *q)
{
	if (!q->async_on)
		return 0;
	q->unmarked_wait = 0;
	if (q->mark_fails)
		return 0;
	q->marks++;
	return 1;
}

static void mock_drain(struct mock_queue *q)
{
	q->unmarked_wait = 0;
	q->drains++;
}

static void sim_signal(struct mock_queue *q, struct mock_fence *f, uint64_t val)
{
	int same_dev = (q && f && (!f->dev || f->dev == q->dev));
	int inner_ok = 0;
	enum umd12_fence_signal_action act;

	if (q->async_on && same_dev) {
		struct mock_inner_fence *inner = mock_ensure_inner(f);

		if (inner && !inner->fail_signal) {
			inner->last_gpu_signal = val;
			inner->gpu_signals++;
			q->gpu_signals++;
			umd12_fence_ring_record(f->inner_values, &f->inner_value_head,
						&f->inner_value_count, &f->inner_min_signalled,
						&f->inner_evicted_max, &f->inner_signalled, val);
			f->last_value = val;
			inner_ok = 1;
		}
	}
	act = umd12_fence_choose_signal(q->async_on, inner_ok, q->unmarked_wait);
	if (act == UMD12_FSIG_ASYNC_DONE)
		return;
	if (act == UMD12_FSIG_ASYNC_MARK && mock_async_mark(q))
		return;
	mock_drain(q);
	if (f)
		f->last_value = val;
}

static void sim_wait(struct mock_queue *q, struct mock_fence *f, uint64_t val)
{
	int same_dev = (!f || !f->dev || f->dev == q->dev);
	struct mock_inner_fence *inner = (same_dev && f) ? f->inner : NULL;
	int gpu_signalled = 0;
	uint64_t completed = 0;
	enum umd12_fence_wait_action act;

	if (same_dev && inner && val && f->inner_value_count) {
		uint64_t max_sig = umd12_fence_load_u64(&f->inner_signalled);

		gpu_signalled = umd12_fence_value_gpu_signalled(f->inner_values,
								f->inner_value_count,
								f->inner_min_signalled,
								f->inner_evicted_max,
								max_sig, val);
	}
	if (same_dev && inner && val && gpu_signalled)
		completed = inner->completed;
	act = umd12_fence_choose_wait(q->async_on, same_dev, inner != NULL,
				      val, gpu_signalled, completed);
	if (act == UMD12_FWAIT_NOOP)
		return;
	if (act == UMD12_FWAIT_GPU && !inner->fail_wait) {
		inner->gpu_waits++;
		q->gpu_waits++;
		q->unmarked_wait = 1;
		return;
	}
	if (act == UMD12_FWAIT_CPU_WAIT && !inner->fail_cpu_wait) {
		inner->cpu_waits++;
		q->cpu_waits++;
		if (inner->completed < val)
			inner->completed = val;
		return;
	}
	mock_drain(q);
}

static void test_decision_matrix(void)
{
	// Signal routing matrix.
	assert(umd12_fence_choose_signal(0, 1, 0) == UMD12_FSIG_DRAIN);
	assert(umd12_fence_choose_signal(0, 0, 0) == UMD12_FSIG_DRAIN);
	assert(umd12_fence_choose_signal(1, 0, 0) == UMD12_FSIG_DRAIN);
	assert(umd12_fence_choose_signal(1, 0, 1) == UMD12_FSIG_DRAIN);
	assert(umd12_fence_choose_signal(1, 1, 0) == UMD12_FSIG_ASYNC_DONE);
	assert(umd12_fence_choose_signal(1, 1, 1) == UMD12_FSIG_ASYNC_MARK);

	// Wait routing matrix: (async_on, same_device, has_inner, value, gpu_signalled, completed).
	// Cross-device always drains, regardless of async/inner state.
	assert(umd12_fence_choose_wait(1, 0, 1, 5, 1, 0) == UMD12_FWAIT_DRAIN);
	assert(umd12_fence_choose_wait(0, 0, 1, 5, 1, 0) == UMD12_FWAIT_DRAIN);
	assert(umd12_fence_choose_wait(1, 0, 0, 0, 0, 0) == UMD12_FWAIT_DRAIN);

	// Value 0 or non-GPU-signalled (InitialValue, CPU Signal, no inner): NOOP (no deadlock).
	assert(umd12_fence_choose_wait(1, 1, 1, 0, 0, 0) == UMD12_FWAIT_NOOP);
	assert(umd12_fence_choose_wait(1, 1, 0, 5, 0, 0) == UMD12_FWAIT_NOOP);
	assert(umd12_fence_choose_wait(1, 1, 1, 100, 0, 0) == UMD12_FWAIT_NOOP);
	assert(umd12_fence_choose_wait(0, 1, 1, 100, 0, 0) == UMD12_FWAIT_NOOP);

	// Already completed on inner fence: NOOP on both async and sync queues.
	assert(umd12_fence_choose_wait(1, 1, 1, 5, 1, 5) == UMD12_FWAIT_NOOP);
	assert(umd12_fence_choose_wait(1, 1, 1, 4, 1, 5) == UMD12_FWAIT_NOOP);
	assert(umd12_fence_choose_wait(0, 1, 1, 5, 1, 5) == UMD12_FWAIT_NOOP);

	// In-flight GPU signal on inner fence: GPU wait for async, CPU wait for sync.
	assert(umd12_fence_choose_wait(1, 1, 1, 5, 1, 4) == UMD12_FWAIT_GPU);
	assert(umd12_fence_choose_wait(1, 1, 1, 0x100000002ull, 1, 0x100000001ull) == UMD12_FWAIT_GPU);
	assert(umd12_fence_choose_wait(0, 1, 1, 5, 1, 4) == UMD12_FWAIT_CPU_WAIT);
	assert(umd12_fence_choose_wait(0, 1, 1, 0x100000002ull, 1, 0x100000001ull) == UMD12_FWAIT_CPU_WAIT);

	// Present ordering skips idle secondary queues.
	assert(!umd12_async_queue_needs_present_wait(0u, 0u));
	assert(!umd12_async_queue_needs_present_wait(10u, 10u));
	assert(!umd12_async_queue_needs_present_wait(10u, 11u));
	assert(umd12_async_queue_needs_present_wait(10u, 9u));
	assert(umd12_async_queue_needs_present_wait(1u, 0u));
}

static void test_ring_and_anti_deadlock(void)
{
	const uintptr_t dev1 = 0x1000u;
	struct mock_queue q_async = { .dev = dev1, .async_on = 1 };
	struct mock_queue q_async2 = { .dev = dev1, .async_on = 1 };
	struct mock_queue q_sync = { .dev = dev1, .async_on = 0 };

	fence_pool_used = 0;

	// Case 1: InitialValue = 100, GPU Signal(101), then Wait(100) -> NOOP, no deadlock!
	struct mock_fence f_init = { .dev = dev1 };
	assert(!umd12_fence_value_gpu_signalled(f_init.inner_values,
						f_init.inner_value_count, f_init.inner_min_signalled,
						f_init.inner_evicted_max, 0u, 0u));
	sim_signal(&q_async, &f_init, 101ull);
	assert(f_init.inner_min_signalled == 101ull);
	assert(umd12_fence_load_u64(&f_init.inner_signalled) == 101ull);
	assert(f_init.inner_value_count == 1u);
	sim_wait(&q_async2, &f_init, 100ull);
	assert(q_async2.gpu_waits == 0 && q_async2.cpu_waits == 0 && q_async2.drains == 0);
	sim_wait(&q_sync, &f_init, 100ull);
	assert(q_sync.gpu_waits == 0 && q_sync.cpu_waits == 0 && q_sync.drains == 0);
	// Waiting on 101 (actually GPU-signalled) DOES synchronize.
	sim_wait(&q_async2, &f_init, 101ull);
	assert(q_async2.gpu_waits == 1 && q_async2.drains == 0);

	// Case 2: GPU Signal(2), interleaved CPU Signal(1), then Wait(1) -> NOOP, no deadlock!
	struct mock_fence f_cpu_mid = { .dev = dev1 };
	sim_signal(&q_async, &f_cpu_mid, 2ull);
	assert(f_cpu_mid.inner_min_signalled == 2ull);
	sim_wait(&q_async2, &f_cpu_mid, 1ull);
	assert(q_async2.gpu_waits == 1 && q_async2.drains == 0);

	// Case 2b: GPU Signal(0) then GPU Signal(2), interleaved CPU Signal(1), Wait(1) -> NOOP!
	struct mock_fence f_zero_gap = { .dev = dev1 };
	sim_signal(&q_async, &f_zero_gap, 0ull);
	assert(f_zero_gap.inner_value_count == 1u && f_zero_gap.inner_min_signalled == 0ull);
	sim_signal(&q_async, &f_zero_gap, 2ull);
	assert(f_zero_gap.inner_value_count == 2u && f_zero_gap.inner_min_signalled == 0ull);
	assert(umd12_fence_value_gpu_signalled(f_zero_gap.inner_values,
					       f_zero_gap.inner_value_count, f_zero_gap.inner_min_signalled,
					       f_zero_gap.inner_evicted_max,
					       umd12_fence_load_u64(&f_zero_gap.inner_signalled), 0ull));
	assert(!umd12_fence_value_gpu_signalled(f_zero_gap.inner_values,
						f_zero_gap.inner_value_count, f_zero_gap.inner_min_signalled,
						f_zero_gap.inner_evicted_max,
						umd12_fence_load_u64(&f_zero_gap.inner_signalled), 1ull));
	sim_wait(&q_async2, &f_zero_gap, 1ull);
	assert(q_async2.gpu_waits == 1 && q_async2.drains == 0);

	// Case 3: Ring wraparound (>64 signals) with gaps.
	// Signal even values 100, 102, ..., 226 (64 signals, count == 64).
	struct mock_fence f_ring = { .dev = dev1 };
	for (uint64_t i = 0; i < UMD12_FENCE_RING_SIZE; i++)
		sim_signal(&q_async, &f_ring, 100ull + i * 2ull);
	assert(f_ring.inner_value_count == UMD12_FENCE_RING_SIZE);
	assert(f_ring.inner_min_signalled == 100ull);
	assert(umd12_fence_load_u64(&f_ring.inner_signalled) == 226ull);
	// Exact membership while count <= 64: odd values rejected, even accepted.
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 226ull, 99ull));
	assert(umd12_fence_value_gpu_signalled(f_ring.inner_values,
					       f_ring.inner_value_count, f_ring.inner_min_signalled,
					       f_ring.inner_evicted_max, 226ull, 100ull));
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 226ull, 101ull));
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 226ull, 227ull));

	// 65th and 66th signals (228, 230) evict 100 and 102; evicted_max becomes 102.
	sim_signal(&q_async, &f_ring, 228ull);
	assert(f_ring.inner_value_count == UMD12_FENCE_RING_SIZE + 1u);
	assert(f_ring.inner_evicted_max == 100ull);
	sim_signal(&q_async, &f_ring, 230ull);
	assert(f_ring.inner_value_count == UMD12_FENCE_RING_SIZE + 1u);
	assert(f_ring.inner_evicted_max == 102ull);
	// Below min_sig or above max_sig: still rejected.
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 230ull, 99ull));
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 230ull, 231ull));
	// Evicted range [min_sig=100, evicted_max=102]: conservatively treated as GPU-signalled.
	assert(umd12_fence_value_gpu_signalled(f_ring.inner_values,
					       f_ring.inner_value_count, f_ring.inner_min_signalled,
					       f_ring.inner_evicted_max, 230ull, 100ull));
	assert(umd12_fence_value_gpu_signalled(f_ring.inner_values,
					       f_ring.inner_value_count, f_ring.inner_min_signalled,
					       f_ring.inner_evicted_max, 230ull, 102ull));
	// Above evicted_max=102: exact ring lookup still rejects unsignalled gaps!
	assert(umd12_fence_value_gpu_signalled(f_ring.inner_values,
					       f_ring.inner_value_count, f_ring.inner_min_signalled,
					       f_ring.inner_evicted_max, 230ull, 104ull));
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 230ull, 105ull));
	assert(!umd12_fence_value_gpu_signalled(f_ring.inner_values,
						f_ring.inner_value_count, f_ring.inner_min_signalled,
						f_ring.inner_evicted_max, 230ull, 229ull));
	assert(umd12_fence_value_gpu_signalled(f_ring.inner_values,
					       f_ring.inner_value_count, f_ring.inner_min_signalled,
					       f_ring.inner_evicted_max, 230ull, 230ull));

	// Case 4: Non-monotonic cross-queue wraparound (101 recorded before 100).
	// Record 101, 100, 102..163 (64 entries), then 166 evicts 101 while
	// values[head] == 100; 101 must remain recognized and unsignalled 165 rejected.
	struct mock_fence f_nonmono = { .dev = dev1 };
	sim_signal(&q_async, &f_nonmono, 101ull);
	sim_signal(&q_async, &f_nonmono, 100ull);
	for (uint64_t v = 102ull; v <= 163ull; v++)
		sim_signal(&q_async, &f_nonmono, v);
	assert(f_nonmono.inner_value_count == UMD12_FENCE_RING_SIZE);
	sim_signal(&q_async, &f_nonmono, 166ull);
	assert(f_nonmono.inner_value_count == UMD12_FENCE_RING_SIZE + 1u);
	assert(f_nonmono.inner_values[f_nonmono.inner_value_head] == 100ull);
	assert(f_nonmono.inner_evicted_max == 101ull);
	assert(umd12_fence_value_gpu_signalled(f_nonmono.inner_values,
					       f_nonmono.inner_value_count,
					       f_nonmono.inner_min_signalled,
					       f_nonmono.inner_evicted_max, 166ull, 101ull));
	assert(umd12_fence_value_gpu_signalled(f_nonmono.inner_values,
					       f_nonmono.inner_value_count,
					       f_nonmono.inner_min_signalled,
					       f_nonmono.inner_evicted_max, 166ull, 100ull));
	assert(!umd12_fence_value_gpu_signalled(f_nonmono.inner_values,
						f_nonmono.inner_value_count,
						f_nonmono.inner_min_signalled,
						f_nonmono.inner_evicted_max, 166ull, 165ull));
	assert(umd12_fence_value_gpu_signalled(f_nonmono.inner_values,
					       f_nonmono.inner_value_count,
					       f_nonmono.inner_min_signalled,
					       f_nonmono.inner_evicted_max, 166ull, 166ull));
}

static void test_mixed_sync_and_cross_device(void)
{
	const uintptr_t dev1 = 0x1000u, dev2 = 0x2000u;
	struct mock_queue async_prod = { .dev = dev1, .async_on = 1 };
	struct mock_queue sync_cons = { .dev = dev1, .async_on = 0 };
	struct mock_queue other_dev_q = { .dev = dev2, .async_on = 1 };
	struct mock_fence f = { .dev = dev1 };

	fence_pool_used = 0;

	// Mixed async-producer -> sync-consumer must CPU-wait on f->inner.
	sim_signal(&async_prod, &f, 7ull);
	assert(f.inner != NULL && async_prod.drains == 0 && f.inner->completed == 0);
	sim_wait(&sync_cons, &f, 7ull);
	assert(sync_cons.cpu_waits == 1 && sync_cons.gpu_waits == 0 && sync_cons.drains == 0);
	assert(f.inner->cpu_waits == 1 && f.inner->completed == 7ull);

	// Already-completed GPU signal on sync consumer is a fast NOOP.
	sim_wait(&sync_cons, &f, 7ull);
	assert(sync_cons.cpu_waits == 1 && sync_cons.drains == 0);

	// CPU-wait failure falls back to drain cleanly.
	sim_signal(&async_prod, &f, 8ull);
	f.inner->fail_cpu_wait = 1;
	sim_wait(&sync_cons, &f, 8ull);
	assert(sync_cons.cpu_waits == 1 && sync_cons.drains == 1);
	f.inner->fail_cpu_wait = 0;

	// Cross-device fence (f->dev != q->dev): both Signal and Wait fall back to drain
	// and never touch f->inner.
	uint32_t sigs_before = f.inner->gpu_signals;
	uint32_t waits_before = f.inner->gpu_waits;
	uint32_t cwaits_before = f.inner->cpu_waits;
	sim_signal(&other_dev_q, &f, 9ull);
	assert(other_dev_q.drains == 1 && other_dev_q.gpu_signals == 0);
	assert(f.inner->gpu_signals == sigs_before);
	sim_wait(&other_dev_q, &f, 8ull);
	assert(other_dev_q.drains == 2 && other_dev_q.gpu_waits == 0 && other_dev_q.cpu_waits == 0);
	assert(f.inner->gpu_waits == waits_before && f.inner->cpu_waits == cwaits_before);

	// Cross-device Signal on a brand-new fence must not lazily allocate inner.
	struct mock_fence f_other = { .dev = dev1 };
	sim_signal(&other_dev_q, &f_other, 1ull);
	assert(f_other.inner == NULL && other_dev_q.drains == 3);
}

static void test_multi_queue_pipeline(void)
{
	const uintptr_t dev1 = 0x1000u;
	struct mock_queue direct = { .dev = dev1, .async_on = 1 };
	struct mock_queue compute = { .dev = dev1, .async_on = 1 };
	struct mock_queue copy = { .dev = dev1, .async_on = 1 };
	struct mock_fence f_dc = { .dev = dev1 }, f_cx = { .dev = dev1 };
	struct mock_fence f_unused = { .dev = dev1 }, f_cpu = { .dev = dev1 };

	fence_pool_used = 0;

	// Unused fence allocates no inner fence.
	assert(f_unused.inner == NULL);

	// Direct executes -> marks -> signals f_dc = 0x100000001.
	assert(mock_async_mark(&direct) == 1);
	sim_signal(&direct, &f_dc, 0x100000001ull);
	assert(f_dc.inner != NULL && direct.drains == 0 && direct.gpu_signals == 1);
	assert(umd12_fence_load_u64(&f_dc.inner_signalled) == 0x100000001ull);

	// Compute waits on f_dc (in-flight -> GPU wait, zero drain!).
	sim_wait(&compute, &f_dc, 0x100000001ull);
	assert(compute.drains == 0 && compute.gpu_waits == 1 && compute.unmarked_wait == 1);

	// Compute executes (clears unmarked_wait via mark), then signals f_cx = 1.
	assert(mock_async_mark(&compute) == 1);
	assert(compute.unmarked_wait == 0);
	sim_signal(&compute, &f_cx, 1ull);
	assert(compute.drains == 0 && compute.marks == 1 && compute.gpu_signals == 1);

	// Copy waits on f_cx = 1 -> GPU wait, then pure relay Wait -> Signal (no Execute!).
	sim_wait(&copy, &f_cx, 1ull);
	assert(copy.drains == 0 && copy.gpu_waits == 1 && copy.unmarked_wait == 1);
	sim_signal(&copy, &f_cx, 2ull);
	// Pure Wait -> Signal relay must have emitted an async mark (zero drains!).
	assert(copy.drains == 0 && copy.marks == 1 && copy.unmarked_wait == 0);

	// Once inner fence completes >= 2, subsequent Wait skips GPU wait cleanly.
	f_cx.inner->completed = 2ull;
	sim_wait(&direct, &f_cx, 2ull);
	assert(direct.drains == 0 && direct.gpu_waits == 0 && direct.unmarked_wait == 0);

	// Anti-deadlock: waiting on a CPU-signalled / InitialValue fence (never GPU-signalled)
	// must NOT queue a GPU wait or drain.
	sim_wait(&direct, &f_cpu, 42ull);
	assert(direct.drains == 0 && direct.gpu_waits == 0 && f_cpu.inner == NULL);

	// Wait for value 0 is always a zero-cost no-op.
	sim_wait(&direct, &f_cpu, 0ull);
	assert(direct.drains == 0 && direct.gpu_waits == 0);

	// If inner creation fails on Signal, falls back to drain.
	f_unused.fail_create = 1;
	sim_signal(&direct, &f_unused, 1ull);
	assert(direct.drains == 1 && f_unused.last_value == 1ull);

	// Sync queue Signal drains; Wait on that sync-signalled value is NOOP (not GPU-signalled).
	struct mock_queue sync_q = { .dev = dev1, .async_on = 0 };
	sim_signal(&sync_q, &f_dc, 99ull);
	assert(sync_q.drains == 1 && sync_q.gpu_signals == 0);
	sim_wait(&sync_q, &f_dc, 99ull);
	assert(sync_q.drains == 1 && sync_q.gpu_waits == 0 && sync_q.cpu_waits == 0);

	// Relay Wait -> Signal when mark fails falls back to drain.
	f_cx.inner->completed = 0;
	copy.mark_fails = 1;
	sim_wait(&copy, &f_cx, 2ull);
	assert(copy.unmarked_wait == 1);
	sim_signal(&copy, &f_cx, 3ull);
	assert(copy.drains == 1 && copy.unmarked_wait == 0);
}

struct max_ctx {
	volatile int64_t slot;
};

static void *max_worker(void *arg)
{
	struct max_ctx *ctx = arg;
	uint64_t prev = 0;

	for (uint64_t i = 1; i <= 50000u; i++) {
		uint64_t v = (i & 1u) ? (0x8000000000000000ull + i) : (0x100000000ull + i);
		uint64_t cur;

		umd12_fence_record_max(&ctx->slot, v);
		cur = umd12_fence_load_u64(&ctx->slot);
		assert(cur >= prev && cur >= v);
		prev = cur;
	}
	return NULL;
}

static void test_concurrent_record_max(void)
{
	struct max_ctx ctx = { .slot = 0 };
	pthread_t threads[4];

	for (int i = 0; i < 4; i++)
		assert(pthread_create(&threads[i], NULL, max_worker, &ctx) == 0);
	for (int i = 0; i < 4; i++)
		assert(pthread_join(threads[i], NULL) == 0);
	// Largest odd i <= 50000 is 49999.
	assert(umd12_fence_load_u64(&ctx.slot) == 0x8000000000000000ull + 49999ull);
}

struct ring_ctx {
	pthread_rwlock_t lock;
	uint64_t values[UMD12_FENCE_RING_SIZE];
	uint32_t head;
	uint32_t count;
	uint64_t min_sig;
	uint64_t evicted_max;
	volatile int64_t max_sig;
	int done;
};

static void *ring_writer(void *arg)
{
	struct ring_ctx *ctx = arg;

	for (uint64_t v = 1000ull; v < 2000ull; v += 2ull) {
		assert(pthread_rwlock_wrlock(&ctx->lock) == 0);
		umd12_fence_ring_record(ctx->values, &ctx->head, &ctx->count,
					&ctx->min_sig, &ctx->evicted_max, &ctx->max_sig, v);
		assert(pthread_rwlock_unlock(&ctx->lock) == 0);
	}
	__atomic_store_n(&ctx->done, 1, __ATOMIC_RELEASE);
	return NULL;
}

static void *ring_reader(void *arg)
{
	struct ring_ctx *ctx = arg;
	uint64_t snap[UMD12_FENCE_RING_SIZE];

	while (!__atomic_load_n(&ctx->done, __ATOMIC_ACQUIRE)) {
		uint32_t count, n;
		uint64_t min_sig, evicted_max, max_sig;

		assert(pthread_rwlock_rdlock(&ctx->lock) == 0);
		count = ctx->count;
		min_sig = ctx->min_sig;
		evicted_max = ctx->evicted_max;
		max_sig = umd12_fence_load_u64(&ctx->max_sig);
		n = count < UMD12_FENCE_RING_SIZE ? count : UMD12_FENCE_RING_SIZE;
		if (n)
			memcpy(snap, ctx->values, (size_t)n * sizeof(snap[0]));
		assert(pthread_rwlock_unlock(&ctx->lock) == 0);
		if (count) {
			assert(!umd12_fence_value_gpu_signalled(snap, count, min_sig, evicted_max, max_sig, 999ull));
			assert(umd12_fence_value_gpu_signalled(snap, count, min_sig, evicted_max, max_sig, max_sig));
			assert(!umd12_fence_value_gpu_signalled(snap, count, min_sig, evicted_max, max_sig, max_sig + 1ull));
		}
	}
	return NULL;
}

static void test_concurrent_ring(void)
{
	struct ring_ctx ctx;
	pthread_t w, r1, r2;

	memset(&ctx, 0, sizeof(ctx));
	assert(pthread_rwlock_init(&ctx.lock, NULL) == 0);
	assert(pthread_create(&r1, NULL, ring_reader, &ctx) == 0);
	assert(pthread_create(&r2, NULL, ring_reader, &ctx) == 0);
	assert(pthread_create(&w, NULL, ring_writer, &ctx) == 0);
	assert(pthread_join(w, NULL) == 0);
	assert(pthread_join(r1, NULL) == 0);
	assert(pthread_join(r2, NULL) == 0);
	assert(ctx.count == UMD12_FENCE_RING_SIZE + 1u);
	assert(ctx.min_sig == 1000ull);
	assert(umd12_fence_load_u64(&ctx.max_sig) == 1998ull);
	assert(pthread_rwlock_destroy(&ctx.lock) == 0);
}

int main(void)
{
	test_decision_matrix();
	test_ring_and_anti_deadlock();
	test_mixed_sync_and_cross_device();
	test_multi_queue_pipeline();
	test_concurrent_record_max();
	test_concurrent_ring();
	printf("async_fence_test: PASS\n");
	return 0;
}
