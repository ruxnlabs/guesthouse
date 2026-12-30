// SPDX-License-Identifier: MIT
// What a queue's completer does next (umd12_async.c). Apart, so that the one
// rule that matters can be tried without Windows (tests/async_step_test.c):
// the kernel's fence never gets further than the GPU did.

#ifndef UMD12_ASYNC_STEP_H
#define UMD12_ASYNC_STEP_H

enum umd12_async_step {
	UMD12_ASYNC_SIGNAL,	// the kernel's fence to what the GPU has done
	UMD12_ASYNC_IDLE,	// until the next mark
	UMD12_ASYNC_WAIT,	// for the GPU
	UMD12_ASYNC_LOST,	// never signal again, the device is removed
};

// done: the inner fence, all ones once that device is gone. lost: the GPU work
// of this process does not end.
static inline enum umd12_async_step umd12_async_next(unsigned long long done, unsigned long long signalled,
						     unsigned long long issued, int lost)
{
	if (done == ~0ull)
		return UMD12_ASYNC_LOST;
	if (done > signalled)
		return UMD12_ASYNC_SIGNAL;
	if (signalled >= issued)
		return UMD12_ASYNC_IDLE;
	return lost ? UMD12_ASYNC_LOST : UMD12_ASYNC_WAIT;
}

#endif
