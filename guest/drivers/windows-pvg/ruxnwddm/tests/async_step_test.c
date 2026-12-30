// SPDX-License-Identifier: MIT
// The fence of a Direct3D 12 queue against a GPU that stops at any point.
// From ruxnwddm, run:
//   cc -std=c11 -Wall -Wextra -Werror tests/async_step_test.c -o /tmp/async-step-test && /tmp/async-step-test
#include <assert.h>
#include <stdio.h>

#include "../umd12_async_step.h"

int main(void)
{
	unsigned held = 0;

	// The program hands over `most` submits, the GPU ends `ends` of them and
	// then nothing. The loss is noticed `late` looks after that.
	for (unsigned most = 1; most <= 24; most++)
		for (unsigned ends = 0; ends <= most; ends++)
			for (unsigned late = 0; late < 4; late++) {
				unsigned long long done = 0, signalled = 0, issued = 0;
				enum umd12_async_step step = UMD12_ASYNC_IDLE;
				unsigned looks = 0, waits = 0;

				while (step != UMD12_ASYNC_LOST && looks++ < 200) {
					if (issued < most)
						issued++;
					if (done < ends && looks % 3 == 0)
						done++;
					step = umd12_async_next(done, signalled, issued,
								done == ends && issued == most && waits > late);
					if (step == UMD12_ASYNC_SIGNAL)
						signalled = done;
					if (step == UMD12_ASYNC_WAIT && done == ends && issued == most)
						waits++;
					assert(signalled <= done);
				}
				// All that ended is told, and nothing else ever is.
				assert(signalled == ends);
				assert((step == UMD12_ASYNC_LOST) == (ends < most));
				held += step == UMD12_ASYNC_LOST;
			}
	// Work that ended in the last look still counts, loss or not.
	assert(umd12_async_next(5, 4, 9, 1) == UMD12_ASYNC_SIGNAL);
	assert(umd12_async_next(5, 5, 9, 1) == UMD12_ASYNC_LOST);
	assert(umd12_async_next(9, 9, 9, 1) == UMD12_ASYNC_IDLE);
	assert(umd12_async_next(~0ull, 4, 9, 0) == UMD12_ASYNC_LOST);
	printf("async_step_test: PASS, %u queues held\n", held);
	return 0;
}
