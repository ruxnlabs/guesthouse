// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Waking the threads that wait on a child ring. Several do at once: the
// WAIT control of a retire or completion thread, a queue call waiting for
// room, a destroy waiting for an object's last stamp, a synchronous submit
// or sync, and in a Vulkan program several of these from different
// threads. Before 0.3.109 they all slept on one SynchronizationEvent, which
// the completion's DPC set once: one waiter woke (not always the one whose
// stamp had come), and every other slept to its recheck, 20 ms for a stamp
// and a timer tick (15.6 ms unless raised) for room.
//
// Now each waiter has an event of its own, on the ring's list from before
// it last looks at its condition until it leaves. The DPC sets every event
// on the list, so no completion is missed by anyone listed: a completion
// after the look sets the event, which stays set until the waiter clears it
// before its next look. The recheck timeout stays only as a safety net for
// an interrupt that comes late or not at all; when it runs out and the
// condition is already true, that is counted (wake_missed, with the time
// slept), so a run shows whether wakes still go missing.

#include "pvg_task.h"

void ruxnwddm_child_wake_init(RUXNWDDM_CHILD_RING *c)
{
	KeInitializeSpinLock(&c->waiters_lock);
	InitializeListHead(&c->waiters);
}

// Sets every listed waiter's event, and counts how many there were. From
// the DPC, or from a thread that ends the ring's use (any IRQL up to
// DISPATCH_LEVEL).
void ruxnwddm_child_wake_all(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c)
{
	RUXNWDDM_CHILD_STATS *s = &a->ring.stats;
	PLIST_ENTRY link;
	ULONG n = 0;
	KIRQL irql;

	KeAcquireSpinLock(&c->waiters_lock, &irql);
	for (link = c->waiters.Flink; link != &c->waiters; link = link->Flink) {
		RUXNWDDM_CHILD_WAITER *w = CONTAINING_RECORD(link, RUXNWDDM_CHILD_WAITER, link);

		KeSetEvent(&w->event, IO_NO_INCREMENT, FALSE);
		n++;
	}
	KeReleaseSpinLock(&c->waiters_lock, irql);
	if (!n)
		InterlockedIncrement64(&s->wake_none);
	else
		InterlockedIncrement64(&s->wake_waiters[min(n, RUXNWDDM_WAKE_BUCKETS) - 1]);
}

// Before the waiter's look at its condition: from then on every wake of the
// ring sets its event. The waiter lives on the caller's stack, which a
// kernel-mode wait keeps resident.
void ruxnwddm_child_waiter_add(RUXNWDDM_CHILD_RING *c, RUXNWDDM_CHILD_WAITER *w)
{
	KIRQL irql;

	KeInitializeEvent(&w->event, NotificationEvent, FALSE);
	KeAcquireSpinLock(&c->waiters_lock, &irql);
	InsertTailList(&c->waiters, &w->link);
	KeReleaseSpinLock(&c->waiters_lock, irql);
}

// On every way out of the wait, so the DPC never sets a gone event.
void ruxnwddm_child_waiter_remove(RUXNWDDM_CHILD_RING *c, RUXNWDDM_CHILD_WAITER *w)
{
	KIRQL irql;

	KeAcquireSpinLock(&c->waiters_lock, &irql);
	RemoveEntryList(&w->link);
	KeReleaseSpinLock(&c->waiters_lock, irql);
}

// Sleeps until a wake or SLICE (100 ns units) is over. TRUE if the safety
// net ran out with no wake; SLEPT gets the time slept. The caller clears
// the event before its next look (KeClearEvent), not here: a wake between
// that look and this sleep must stay set.
BOOLEAN ruxnwddm_child_sleep(RUXNWDDM_CHILD_WAITER *w, LONGLONG slice_100ns, LONGLONG *slept_100ns)
{
	LONGLONG start = (LONGLONG)KeQueryInterruptTime();
	LARGE_INTEGER wait;
	NTSTATUS status;

	wait.QuadPart = -slice_100ns;
	status = KeWaitForSingleObject(&w->event, Executive, KernelMode, FALSE, &wait);
	*slept_100ns = (LONGLONG)KeQueryInterruptTime() - start;
	return status == STATUS_TIMEOUT;
}

// The safety net ran out and the condition was already true.
void ruxnwddm_child_wake_missed(RUXNWDDM_ADAPTER *a, BOOLEAN space, LONGLONG slept_100ns)
{
	RUXNWDDM_CHILD_STATS *s = &a->ring.stats;

	InterlockedIncrement64(space ? &s->space_wake_missed : &s->wake_missed);
	InterlockedExchangeAdd64(space ? &s->space_wake_missed_us : &s->wake_missed_us, slept_100ns / 10);
}
