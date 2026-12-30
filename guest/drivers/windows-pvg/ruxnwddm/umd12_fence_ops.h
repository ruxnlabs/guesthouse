// SPDX-License-Identifier: MIT
//
// Pure routing and monotonic tracking helpers for async D3D12 multi-queue
// fence signals and waits. Shared by umd12_cmdqueue.c, umd12_async.c, and
// host C11 unit tests.

#ifndef RUXNWDDM_UMD12_FENCE_OPS_H
#define RUXNWDDM_UMD12_FENCE_OPS_H

#include <stdint.h>

#define UMD12_FENCE_RING_SIZE	64u

enum umd12_fence_signal_action {
	UMD12_FSIG_DRAIN = 0,
	UMD12_FSIG_ASYNC_DONE = 1,
	UMD12_FSIG_ASYNC_MARK = 2,
};

enum umd12_fence_wait_action {
	UMD12_FWAIT_NOOP = 0,
	UMD12_FWAIT_GPU = 1,
	UMD12_FWAIT_DRAIN = 2,
	UMD12_FWAIT_CPU_WAIT = 3,
};

static inline uint64_t umd12_fence_load_u64(volatile int64_t *slot)
{
#if defined(_WIN32) && !defined(_WIN64)
	return (uint64_t)InterlockedCompareExchange64((volatile LONG64 *)slot, 0, 0);
#else
	return __atomic_load_n((volatile uint64_t *)slot, __ATOMIC_ACQUIRE);
#endif
}

// Monotonically advance *slot to max(*slot, value) using unsigned 64-bit ordering.
static inline void umd12_fence_record_max(volatile int64_t *slot, uint64_t value)
{
	for (;;) {
		uint64_t cur = umd12_fence_load_u64(slot);

		if (value <= cur)
			return;
#if defined(_WIN32)
		if ((uint64_t)InterlockedCompareExchange64((volatile LONG64 *)slot,
							   (LONG64)value, (LONG64)cur) == cur)
			return;
#else
		if (__atomic_compare_exchange_n((volatile uint64_t *)slot, &cur, value,
						0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
			return;
#endif
	}
}

// Record a GPU-signalled value into the 64-entry ring and update min/evicted/max
// bounds. Caller holds f->inner_lock exclusively. count saturates at
// UMD12_FENCE_RING_SIZE + 1 so wraparound state never overflows 32 bits.
static inline void umd12_fence_ring_record(uint64_t values[UMD12_FENCE_RING_SIZE],
					   uint32_t *head, uint32_t *count,
					   uint64_t *min_sig, uint64_t *evicted_max,
					   volatile int64_t *max_sig,
					   uint64_t value)
{
	uint32_t idx = *head & (UMD12_FENCE_RING_SIZE - 1u);

	if (*count >= UMD12_FENCE_RING_SIZE) {
		uint64_t old = values[idx];

		if (*count == UMD12_FENCE_RING_SIZE || old > *evicted_max)
			*evicted_max = old;
	}
	values[idx] = value;
	*head = (idx + 1u) & (UMD12_FENCE_RING_SIZE - 1u);
	if (*count == 0u || value < *min_sig)
		*min_sig = value;
	if (*count <= UMD12_FENCE_RING_SIZE)
		(*count)++;
	umd12_fence_record_max(max_sig, value);
}

// Whether `value` was signalled on the inner GPU fence via q_signal_fence12.
// Rejects values outside [min_sig, max_sig], any value absent when count <= 64,
// and any value absent above evicted_max after wraparound, so CPU
// ID3D12Fence::Signal() or non-zero InitialValue values never cause a Metal wait.
static inline int umd12_fence_value_gpu_signalled(const uint64_t *values,
						  uint32_t count, uint64_t min_sig,
						  uint64_t evicted_max, uint64_t max_sig,
						  uint64_t value)
{
	uint32_t n, i;

	if (!values || count == 0u || value < min_sig || value > max_sig)
		return 0;
	n = count < UMD12_FENCE_RING_SIZE ? count : UMD12_FENCE_RING_SIZE;
	for (i = 0; i < n; i++) {
		if (values[i] == value)
			return 1;
	}
	if (count > UMD12_FENCE_RING_SIZE && value <= evicted_max)
		return 1;
	return 0;
}

// Decide how q_signal_fence12 should finish after attempting an inner queue signal.
static inline enum umd12_fence_signal_action umd12_fence_choose_signal(int async_on,
								       int inner_signalled_ok,
								       int has_unmarked_wait)
{
	if (!async_on || !inner_signalled_ok)
		return UMD12_FSIG_DRAIN;
	return has_unmarked_wait ? UMD12_FSIG_ASYNC_MARK : UMD12_FSIG_ASYNC_DONE;
}

// Decide how q_wait_fence12 should synchronize a queue wait on a fence.
// Cross-device fences fall back to draining the queue. Values not recorded as
// GPU-signalled (InitialValue, CPU ID3D12Fence::Signal, sync-queue signals)
// return NOOP so we never deadlock waiting on an inner MTLSharedEvent.
// Sync queues waiting on an in-flight async GPU signal CPU-wait on inner.
static inline enum umd12_fence_wait_action umd12_fence_choose_wait(int async_on,
								   int same_device,
								   int has_inner,
								   uint64_t value,
								   int gpu_signalled,
								   uint64_t inner_completed)
{
	if (!same_device)
		return UMD12_FWAIT_DRAIN;
	if (value == 0u || !has_inner || !gpu_signalled)
		return UMD12_FWAIT_NOOP;
	if (inner_completed >= value)
		return UMD12_FWAIT_NOOP;
	return async_on ? UMD12_FWAIT_GPU : UMD12_FWAIT_CPU_WAIT;
}

// Whether another async queue still has marks not yet signalled to dxgkrnl.
static inline int umd12_async_queue_needs_present_wait(uint64_t issued, uint64_t signalled)
{
	return issued != 0u && signalled < issued;
}

#endif
