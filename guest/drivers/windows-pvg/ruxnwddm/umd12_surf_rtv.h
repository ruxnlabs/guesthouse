// SPDX-License-Identifier: MIT
//
// Lock-free seqlocked bounds check for swapchain RTV descriptor tracking.
// Shared by umd12_cmdqueue.c and host C11 concurrency tests.

#ifndef RUXNWDDM_UMD12_SURF_RTV_H
#define RUXNWDDM_UMD12_SURF_RTV_H

#include <stdint.h>

struct umd12_surf_rtv_bounds {
	uint32_t seq;		// even = stable snapshot, odd = writer updating
	uint32_t count;		// active swapchain RTV entries
	uintptr_t min_ptr;	// smallest active cpu_ptr (0 when count == 0)
	uintptr_t max_ptr;	// largest active cpu_ptr (0 when count == 0)
	uint32_t rtv_inc;	// cached RTV descriptor increment size
};

struct umd12_surf_rtv_snap {
	uint32_t count;
	uintptr_t min_ptr;
	uintptr_t max_ptr;
	uint32_t rtv_inc;
};

static inline void umd12_surf_rtv_pause(void)
{
#if defined(_WIN32)
	YieldProcessor();
#elif defined(__aarch64__) || defined(__arm__)
	__asm__ __volatile__("yield" ::: "memory");
#elif defined(__x86_64__) || defined(__i386__)
	__asm__ __volatile__("pause" ::: "memory");
#endif
}

// Publish precomputed swapchain RTV bounds. Caller must hold surf_rtv_lock
// exclusively so only one writer mutates the seqlock at a time.
static inline void umd12_surf_rtv_bounds_publish(struct umd12_surf_rtv_bounds *b,
						 uint32_t count, uintptr_t min_ptr,
						 uintptr_t max_ptr, uint32_t rtv_inc)
{
	uint32_t seq = __atomic_load_n(&b->seq, __ATOMIC_RELAXED);

	__atomic_store_n(&b->seq, seq + 1u, __ATOMIC_RELAXED);
	__atomic_thread_fence(__ATOMIC_RELEASE);
	__atomic_store_n(&b->count, count, __ATOMIC_RELAXED);
	__atomic_store_n(&b->min_ptr, min_ptr, __ATOMIC_RELAXED);
	__atomic_store_n(&b->max_ptr, max_ptr, __ATOMIC_RELAXED);
	__atomic_store_n(&b->rtv_inc, rtv_inc, __ATOMIC_RELAXED);
	__atomic_store_n(&b->seq, seq + 2u, __ATOMIC_RELEASE);
}

// Read a tear-free snapshot of the swapchain RTV bounds without locking.
// Retries if a writer is concurrently mutating the bounds.
static inline void umd12_surf_rtv_bounds_read(const struct umd12_surf_rtv_bounds *b,
					      struct umd12_surf_rtv_snap *out)
{
	for (;;) {
		uint32_t s1 = __atomic_load_n(&b->seq, __ATOMIC_ACQUIRE);

		if (s1 & 1u) {
			umd12_surf_rtv_pause();
			continue;
		}
		out->count = __atomic_load_n(&b->count, __ATOMIC_RELAXED);
		out->min_ptr = __atomic_load_n(&b->min_ptr, __ATOMIC_RELAXED);
		out->max_ptr = __atomic_load_n(&b->max_ptr, __ATOMIC_RELAXED);
		out->rtv_inc = __atomic_load_n(&b->rtv_inc, __ATOMIC_RELAXED);
		__atomic_thread_fence(__ATOMIC_ACQUIRE);
		if (__atomic_load_n(&b->seq, __ATOMIC_RELAXED) == s1)
			return;
		umd12_surf_rtv_pause();
	}
}

static inline int umd12_surf_rtv_may_hit(const struct umd12_surf_rtv_snap *snap, uintptr_t cpu_ptr)
{
	return snap->count != 0u && cpu_ptr >= snap->min_ptr && cpu_ptr <= snap->max_ptr;
}

// Returns 1 if any handle in [start, start + (count - 1) * inc] can intersect
// [snap->min_ptr, snap->max_ptr], or if the end computation overflows uintptr_t.
static inline int umd12_surf_rtv_range_may_hit(const struct umd12_surf_rtv_snap *snap,
					       uintptr_t start, uint32_t count, uint32_t inc,
					       uintptr_t *last_out, int *overflow_out)
{
	uintptr_t span, last;

	if (overflow_out)
		*overflow_out = 0;
	if (snap->count == 0u || count == 0u) {
		if (last_out)
			*last_out = start;
		return 0;
	}
	if (count == 1u) {
		if (last_out)
			*last_out = start;
		return start >= snap->min_ptr && start <= snap->max_ptr;
	}
	if (__builtin_mul_overflow((uintptr_t)(count - 1u), (uintptr_t)inc, &span) ||
	    __builtin_add_overflow(start, span, &last)) {
		if (last_out)
			*last_out = ~(uintptr_t)0;
		if (overflow_out)
			*overflow_out = 1;
		return 1;
	}
	if (last_out)
		*last_out = last;
	return !(last < snap->min_ptr || start > snap->max_ptr);
}

#endif
