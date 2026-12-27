// SPDX-License-Identifier: MIT
//
// A device whose GPU work does not end, or of which that is not known any more:
// dev->removed. The runtime is told, and gives all of the program's fences
// their last value. Without that it would signal them as if the work were done,
// as soon as the queue's kernel context has nothing left to wait for. So every
// DDI call that waits for the GPU tells it before it returns
// (umd12_tell_removed), and a queue does before it goes.

#include "umd12.h"

// dev->loss_told
enum { TELLING = 1, TOLD };

BOOL umd12_is_removed(UMD12_DEVICE *dev)
{
	return InterlockedCompareExchange(&dev->removed, 0, 0) != 0;
}

void umd12_set_removed(UMD12_DEVICE *dev)
{
	InterlockedExchange(&dev->removed, 1);
}

// With no lock held: tells the runtime once. TRUE: the device is removed.
BOOL umd12_report_loss(UMD12_DEVICE *dev)
{
	LONG me = (LONG)GetCurrentThreadId();
	ULONGLONG start;

	if (!dev || (!umd12_inner_gpu_lost(dev) && !umd12_is_removed(dev)))
		return FALSE;
	if (!InterlockedCompareExchange(&dev->loss_told, TELLING, 0)) {
		InterlockedExchange(&dev->loss_teller, me);
		umd12_error(dev, DXGI_ERROR_DEVICE_REMOVED, "GPU work that did not end");
		InterlockedExchange(&dev->loss_told, TOLD);
	} else if (InterlockedCompareExchange(&dev->loss_teller, 0, 0) != me) {
		// The runtime must know before this call returns, too. Not for
		// ever, as it may hold something the other thread needs. This
		// very thread is back here when the runtime calls while it is told.
		start = GetTickCount64();
		while (InterlockedCompareExchange(&dev->loss_told, 0, 0) == TELLING && GetTickCount64() - start < 1000)
			Sleep(1);
	}
	return TRUE;
}

// At the end of a DDI call that waited or handed work over: the loss may have
// come within it, and the program may do nothing after it but wait.
void umd12_tell_removed(UMD12_DEVICE *dev)
{
	umd12_report_loss(dev);
}

// From the thread that waits for the GPU: a program that only waits for its
// fence makes no DDI call that could tell the runtime. The runtime takes work for
// a thread of its own (pfnQueueBackgroundProcessingWorkCb), but never ran it.
void umd12_queue_loss_report(UMD12_DEVICE *dev)
{
	umd12_set_removed(dev);
	umd12_report_loss(dev);
}
