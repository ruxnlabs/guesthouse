// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// The child rings' counters (RUXNWDDM_CHILD_STATS), for wddmtool pvg: the
// time a queue call waited for room, WAIT controls, and the time from a
// command's queue to the interrupt that completed it. Interlocked adds
// only, so they are always on.

#include "pvg_task.h"

// The child rings' counters (RUXNWDDM_CHILD_STATS): interlocked adds only.
LONG64 ruxnwddm_child_us_since(RUXNWDDM_CHILD_STATS *s, LONG64 start_qpc)
{
	LARGE_INTEGER freq;
	LONG64 now = KeQueryPerformanceCounter(&freq).QuadPart;

	InterlockedExchange64(&s->qpc_frequency, freq.QuadPart);
	return (now - start_qpc) * 1000000 / freq.QuadPart;
}

static void stat_max(volatile LONG64 *max, LONG64 value)
{
	LONG64 seen;

	while ((seen = *max) < value && InterlockedCompareExchange64(max, value, seen) != seen)
		;
}

// The time a queue call waited for room, counted when it is over.
void ruxnwddm_child_stall_done(RUXNWDDM_ADAPTER *a, LONG64 start)
{
	RUXNWDDM_CHILD_STATS *s = &a->ring.stats;
	LONG64 us = ruxnwddm_child_us_since(s, start);

	InterlockedExchangeAdd64(&s->space_us, us);
	stat_max(&s->space_max_us, us);
}

// The commands a child ring's cell has gone past, from OLD to NEW: how long
// each took from its queue to this interrupt. A stamp whose low word is 0 is
// never given (child_next_stamp).
void ruxnwddm_child_completed(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, ULONG old, ULONG new,
			      BOOLEAN *advanced)
{
	RUXNWDDM_CHILD_STATS *s = &a->ring.stats;
	LARGE_INTEGER freq;
	LONG64 now = KeQueryPerformanceCounter(&freq).QuadPart;
	ULONG stamp, count = min((ULONG)(new - old), (ULONG)RUXNWDDM_CHILD_JOBS);

	InterlockedExchange64(&s->qpc_frequency, freq.QuadPart);
	*advanced = TRUE;
	for (stamp = new - count + 1; count; stamp++, count--) {
		RUXNWDDM_CHILD_JOB *job = &c->jobs[stamp % RUXNWDDM_CHILD_JOBS];
		LONG64 queued = stamp ? InterlockedExchange64(&job->queued_at, 0) : 0;
		LONG64 us;
		ULONG bucket;

		if (!queued || (ULONG)job->stamp != stamp)
			continue;
		us = (now - queued) * 1000000 / freq.QuadPart;
		for (bucket = 0; bucket < RUXNWDDM_LATENCY_BUCKETS - 1 && us >= (250LL << bucket); bucket++)
			;
		InterlockedIncrement64(&s->latency[bucket]);
		stat_max(&s->latency_max_us, us);
		InterlockedIncrement64(&s->irq_stamps);
	}
	// The first and last such interrupt: with the counts, a rate a second.
	InterlockedCompareExchange64(&s->irq_first_qpc, now, 0);
	InterlockedExchange64(&s->irq_last_qpc, now);
}

// A WAIT control's wait, with its time counted (count, total, longest).
NTSTATUS ruxnwddm_child_wait_counted(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, LONG generation,
				     ULONG64 stamp, ULONG timeout_ms)
{
	RUXNWDDM_CHILD_STATS *s = &a->ring.stats;
	LONG64 start = KeQueryPerformanceCounter(NULL).QuadPart;
	NTSTATUS status = ruxnwddm_child_wait(a, c, generation, stamp, timeout_ms);
	LONG64 us = ruxnwddm_child_us_since(s, start);

	InterlockedIncrement64(&s->wait_calls);
	InterlockedExchangeAdd64(&s->wait_us, us);
	stat_max(&s->wait_max_us, us);
	return status;
}
