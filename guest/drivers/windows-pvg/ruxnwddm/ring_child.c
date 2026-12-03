// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Per-task child rings (ids 1..63): each open task gets a 64 KiB child ring
// so GPU submits and waits run concurrently without serializing against
// Ring 0 or starving dwm.exe. A refused command is handled as the Linux
// driver's pvg_child_look() does: see child_look() and ring_child_refusal.c.

#include "pvg_task.h"

#define CHILD_RECHECK_MS	20
// A queue call waiting for room looks again this often with no wake: the
// device's read position moves with no interrupt of its own.
#define CHILD_ROOM_RECHECK_MS	2
#define CHILD_SPACE_MS		600000	// as long as TASK_TIMEOUT_MS: the device reads nothing while it compiles
#define CHILD_TICKS_PER_MS	10000LL
#define CHILD_MAX_WORDS		15000

static volatile ULONG *child_desc(RUXNWDDM_ADAPTER *a, ULONG id)
{
	return (volatile ULONG *)((volatile UCHAR *)a->ring.root.va +
				  RUXNWDDM_CHILD_DESC_AT + (id - 1) * RUXNWDDM_CHILD_DESC_BYTES);
}

// A ring's lock, with the time waited for it counted when it was not free.
static void child_lock(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c)
{
	RUXNWDDM_CHILD_STATS *s = &a->ring.stats;
	LARGE_INTEGER none = { 0 };
	LONG64 start;
	LONG64 us;

	if (KeWaitForSingleObject(&c->lock.event, Executive, KernelMode, FALSE, &none) == STATUS_SUCCESS)
		return;
	start = KeQueryPerformanceCounter(NULL).QuadPart;
	ruxnwddm_lock(&c->lock);
	us = ruxnwddm_child_us_since(s, start);
	InterlockedIncrement64(&s->lock_waits);
	InterlockedExchangeAdd64(&s->lock_us, us);
}

void ruxnwddm_children_init(RUXNWDDM_ADAPTER *a)
{
	ULONG i;

	KeInitializeSpinLock(&a->ring.child_alloc_lock);
	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		RUXNWDDM_CHILD_RING *c = &a->ring.children[i];

		RtlZeroMemory(c, sizeof(*c));
		c->id = i;
		ruxnwddm_lock_init(&c->lock);
		ruxnwddm_child_wake_init(c);
	}
}

void ruxnwddm_children_stop(RUXNWDDM_ADAPTER *a)
{
	ULONG i;

	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		RUXNWDDM_CHILD_RING *c = &a->ring.children[i];

		if (c->defined) {
			c->defined = FALSE;
			InterlockedIncrement(&c->generation);
			ruxnwddm_child_wake_all(a, c);
		}
	}
}

void ruxnwddm_children_irq(RUXNWDDM_ADAPTER *a)
{
	ULONG i;
	BOOLEAN advanced = FALSE;

	if (!a->ring.mem || !a->ring.root.va)
		return;
	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		RUXNWDDM_CHILD_RING *c = &a->ring.children[i];
		ULONG s;

		if (!c->defined)
			continue;
		s = a->ring.mem[i];
		if ((LONG)s != c->irq_stamp) {
			ruxnwddm_child_completed(a, c, (ULONG)c->irq_stamp, s, &advanced);
			InterlockedExchange(&c->irq_stamp, (LONG)s);
			InterlockedExchange(&c->need_wake, 1);
		}
		if (child_desc(a, i)[2] != RUXNWDDM_CHILD_NO_FAULT) {
			InterlockedExchange(&c->faulted, 1);
			InterlockedExchange(&c->need_wake, 1);
		}
	}
	if (advanced)
		InterlockedIncrement64(&a->ring.stats.irq_children);
}

void ruxnwddm_children_dpc(RUXNWDDM_ADAPTER *a)
{
	ULONG i;

	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		RUXNWDDM_CHILD_RING *c = &a->ring.children[i];

		if (InterlockedExchange(&c->need_wake, 0))
			ruxnwddm_child_wake_all(a, c);
	}
}

static void child_free_pages(RUXNWDDM_CHILD_RING *c)
{
	ULONG i;

	for (i = 0; i < RUXNWDDM_CHILD_PAGES; i++)
		ruxnwddm_free_pages(&c->ring_pages[i]);
	ruxnwddm_free_pages(&c->list_page);
}

NTSTATUS ruxnwddm_child_alloc(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING **out)
{
	RUXNWDDM_CHILD_RING *c = NULL;
	volatile ULONG *desc;
	volatile ULONG *list;
	KIRQL irql;
	NTSTATUS status;
	ULONG i;

	*out = NULL;
	if (!a->ring.on || !a->ring.root.va || !a->ring.mem)
		return STATUS_DEVICE_NOT_READY;

	KeAcquireSpinLock(&a->ring.child_alloc_lock, &irql);
	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		if (!a->ring.children[i].in_use) {
			a->ring.children[i].in_use = TRUE;
			c = &a->ring.children[i];
			break;
		}
	}
	KeReleaseSpinLock(&a->ring.child_alloc_lock, irql);
	if (!c)
		return STATUS_INSUFFICIENT_RESOURCES;

	status = ruxnwddm_alloc_pages(&c->list_page, RUXNWDDM_PAGE_SIZE);
	if (!NT_SUCCESS(status))
		goto err_slot;
	for (i = 0; i < RUXNWDDM_CHILD_PAGES; i++) {
		status = ruxnwddm_alloc_pages(&c->ring_pages[i], RUXNWDDM_PAGE_SIZE);
		if (!NT_SUCCESS(status))
			goto err_pages;
		RtlZeroMemory(c->ring_pages[i].va, RUXNWDDM_PAGE_SIZE);
	}
	RtlZeroMemory(c->list_page.va, RUXNWDDM_PAGE_SIZE);
	list = (volatile ULONG *)c->list_page.va;
	for (i = 0; i < RUXNWDDM_CHILD_PAGES; i++)
		list[i] = ruxnwddm_page_number(&c->ring_pages[i]);

	ruxnwddm_lock(&c->lock);
	c->written = 0;
	c->last_stamp = 0;
	c->completed_stamp = 0;
	c->irq_stamp = 0;
	c->faulted = 0;
	c->need_wake = 0;
	ruxnwddm_child_refusals_reset(c);
	a->ring.mem[c->id] = 0;
	InterlockedIncrement(&c->generation);

	desc = child_desc(a, c->id);
	desc[0] = 0;
	desc[1] = 0;
	desc[2] = RUXNWDDM_CHILD_NO_FAULT;
	desc[3] = c->id;
	desc[4] = ruxnwddm_page_number(&c->list_page);
	KeMemoryBarrier();
	ruxnwddm_unlock(&c->lock);

	i = c->id;
	status = ruxnwddm_ring_send(a, RUXNPVG_CMD_DEFINE_RING, &i, 1, 0);
	if (NT_SUCCESS(status) && !(child_desc(a, c->id)[3] & RUXNWDDM_CHILD_DEFINED))
		status = STATUS_DEVICE_DATA_ERROR;
	if (!NT_SUCCESS(status))
		goto err_pages;

	c->defined = TRUE;
	*out = c;
	return STATUS_SUCCESS;

err_pages:
	child_free_pages(c);
err_slot:
	KeAcquireSpinLock(&a->ring.child_alloc_lock, &irql);
	c->in_use = FALSE;
	KeReleaseSpinLock(&a->ring.child_alloc_lock, irql);
	return status;
}

void ruxnwddm_child_free(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c)
{
	ULONG id;
	LONG gen;
	NTSTATUS status;
	KIRQL irql;

	if (!c)
		return;
	id = c->id;
	gen = c->generation;
	if (c->defined && c->last_stamp)
		ruxnwddm_child_wait(a, c, gen, (ULONG64)c->last_stamp, TASK_TIMEOUT_MS);

	c->defined = FALSE;
	InterlockedIncrement(&c->generation);
	ruxnwddm_child_wake_all(a, c);

	status = ruxnwddm_ring_send(a, RUXNPVG_CMD_DELETE_RING, &id, 1, 0);
	if (!NT_SUCCESS(status)) {
		// Host may still read/write these pages if delete failed.
		return;
	}
	if (a->ring.mem)
		a->ring.mem[id] = 0;
	child_free_pages(c);
	KeAcquireSpinLock(&a->ring.child_alloc_lock, &irql);
	c->in_use = FALSE;
	KeReleaseSpinLock(&a->ring.child_alloc_lock, irql);
}

static LONG64 child_advance_completed(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c)
{
	for (;;) {
		LONG64 cur = InterlockedCompareExchange64(&c->completed_stamp, 0, 0);
		ULONG hw = a->ring.mem ? a->ring.mem[c->id] : (ULONG)c->irq_stamp;
		LONG diff = (LONG)(hw - (ULONG)cur);
		ULONG64 last = (ULONG64)InterlockedCompareExchange64(&c->last_stamp, 0, 0);
		LONG64 next;

		if (diff <= 0)
			return cur;
		next = cur + (LONG64)diff;
		if ((ULONG64)next > last)
			next = (LONG64)last;
		if (next <= cur)
			return cur;
		if (InterlockedCompareExchange64(&c->completed_stamp, next, cur) == cur)
			return next;
	}
}

// Has the device skip a refused command after noting the command's stamp,
// once for each refusal, as pvg_child_look() in the Linux driver. Under the
// ring's lock, from both the queue and the wait path, so whichever comes
// first notes it for every waiter. The lock is an event, for PASSIVE_LEVEL:
// the interrupt routine only latches faulted and wakes the ring.
static void child_look(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c)
{
	LONG64 completed;
	ULONG64 stamp;
	ULONG at;

	if (!a->ring.root.va || !c->defined)
		return;
	InterlockedExchange(&c->faulted, 0);
	// The cell is read before the place: while the place is named the
	// device holds the refused stamp back, so the refused command is
	// still among the ones past what the cell says here.
	completed = child_advance_completed(a, c);
	KeMemoryBarrier();
	at = child_desc(a, c->id)[2];
	if (at == RUXNWDDM_CHILD_NO_FAULT) {
		c->resumed_at = RUXNWDDM_CHILD_NO_FAULT;
		return;
	}
	stamp = ruxnwddm_child_job_at(c, at, (ULONG64)completed);
	// The place stays named until the device has taken the resume. A new
	// refusal at the same place is another command's.
	if (at == c->resumed_at && (!stamp || stamp == c->resumed_stamp))
		return;
	c->resumed_at = at;
	c->resumed_stamp = stamp;
	ruxnwddm_child_refusal_note(c, stamp, (ULONG64)completed);
	InterlockedIncrement64(&a->ring.refused);
	// The device has read past the refused command; the resume has it
	// hand over the stamps it holds back, the refused command's own too.
	ruxnwddm_write(a, REG_RING_RESUME_CHILD, c->id);
}

// The stamp the next command gets. The device's cell is 32 bits and a fresh
// ring's is 0, so a stamp whose low word is 0 is skipped.
static ULONG64 child_next_stamp(RUXNWDDM_CHILD_RING *c)
{
	ULONG64 stamp = (ULONG64)InterlockedCompareExchange64(&c->last_stamp, 0, 0) + 1;

	if ((ULONG)stamp == 0)
		stamp++;
	return stamp;
}

// Whether a command of LENGTH bytes fits: nothing the device has not read
// is written over, and the command's slot in the table of jobs holds none
// still in flight.
static BOOLEAN child_has_room(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, ULONG length)
{
	ULONG read = child_desc(a, c->id)[1];
	ULONG64 completed = (ULONG64)child_advance_completed(a, c);

	return (c->written - read) + length <= RUXNWDDM_CHILD_BYTES &&
	       child_next_stamp(c) - completed <= RUXNWDDM_CHILD_JOBS;
}

static void child_write_word(RUXNWDDM_CHILD_RING *c, ULONG byte_off, ULONG val)
{
	ULONG within = byte_off % RUXNWDDM_CHILD_BYTES;
	ULONG page_idx = within >> RUXNWDDM_PAGE_SHIFT;
	ULONG word_idx = (within & (RUXNWDDM_PAGE_SIZE - 1)) >> 2;

	((volatile ULONG *)c->ring_pages[page_idx].va)[word_idx] = val;
}

NTSTATUS ruxnwddm_child_queue(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, ULONG number,
			      const ULONG *payload, ULONG words, ULONG64 *stamp_out)
{
	ULONG length = 12 + 4 * words;
	LONGLONG deadline = (LONGLONG)KeQueryInterruptTime() + CHILD_SPACE_MS * CHILD_TICKS_PER_MS;
	ULONG64 stamp;
	ULONG at, i;
	LONG64 stalled_at = 0;
	RUXNWDDM_CHILD_WAITER w;
	BOOLEAN listed = FALSE;

	if (!c || words > CHILD_MAX_WORDS)
		return STATUS_INVALID_PARAMETER;
	InterlockedIncrement64(&a->ring.stats.queue_calls);

	for (;;) {
		if (listed)
			KeClearEvent(&w.event);
		child_lock(a, c);
		if (!a->ring.on || !c->defined) {
			ruxnwddm_unlock(&c->lock);
			if (listed)
				ruxnwddm_child_waiter_remove(c, &w);
			return STATUS_DEVICE_NOT_READY;
		}
		child_look(a, c);
		if (child_has_room(a, c, length))
			break;
		ruxnwddm_unlock(&c->lock);

		if (!stalled_at) {
			stalled_at = KeQueryPerformanceCounter(NULL).QuadPart;
			InterlockedIncrement64(&a->ring.stats.queue_stalled);
		}

		if ((LONGLONG)KeQueryInterruptTime() >= deadline) {
			ruxnwddm_child_stall_done(a, stalled_at);
			if (listed)
				ruxnwddm_child_waiter_remove(c, &w);
			return STATUS_DEVICE_BUSY;
		}
		// Listed before the next look, so the completion that frees
		// room wakes this thread whoever else waits on the ring.
		if (!listed) {
			ruxnwddm_child_waiter_add(c, &w);
			listed = TRUE;
			continue;
		}
		// Room comes with a completion (a command done frees its slot
		// and the bytes the device has read), which wakes this thread.
		// No spinning; the timeout is only the safety net, counted when
		// it finds the room already there.
		{
			LONGLONG slept;

			InterlockedIncrement64(&a->ring.stats.space_waits);
			if (ruxnwddm_child_sleep(&w, CHILD_ROOM_RECHECK_MS * CHILD_TICKS_PER_MS, &slept) &&
			    child_has_room(a, c, length))
				ruxnwddm_child_wake_missed(a, TRUE, slept);
		}
	}

	if (listed)
		ruxnwddm_child_waiter_remove(c, &w);
	if (stalled_at)
		ruxnwddm_child_stall_done(a, stalled_at);
	stamp = child_next_stamp(c);
	at = c->written;
	ruxnwddm_child_job_add(c, stamp, at, length);
	child_write_word(c, at, number);
	child_write_word(c, at + 4, length);
	child_write_word(c, at + 8, (ULONG)stamp);
	for (i = 0; i < words; i++)
		child_write_word(c, at + 12 + i * 4, payload[i]);

	KeMemoryBarrier();
	InterlockedExchange64(&c->last_stamp, (LONG64)stamp);
	c->written += length;
	child_desc(a, c->id)[0] = c->written;
	KeMemoryBarrier();
	ruxnwddm_write(a, REG_RING_WAKE, c->id);
	InterlockedIncrement64(&a->ring.sent);
	ruxnwddm_unlock(&c->lock);

	*stamp_out = stamp;
	return STATUS_SUCCESS;
}

// Whether a stamp of a ring is reached, or its task's use of the ring is
// over. No lock and no wait: a refused command is only seen here once a
// waiter has had the device skip it (child_look).
BOOLEAN ruxnwddm_child_done(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, LONG generation, ULONG64 stamp)
{
	if (!c || !stamp || c->generation != generation || !c->defined)
		return TRUE;
	return (ULONG64)child_advance_completed(a, c) >= stamp;
}

NTSTATUS ruxnwddm_child_wait(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, LONG generation,
			     ULONG64 stamp, ULONG timeout_ms)
{
	LONGLONG deadline = (LONGLONG)KeQueryInterruptTime() + (LONGLONG)timeout_ms * CHILD_TICKS_PER_MS;
	RUXNWDDM_CHILD_WAITER w;
	BOOLEAN listed = FALSE;
	NTSTATUS status;

	if (!c || !stamp)
		return STATUS_SUCCESS;

	for (;;) {
		LONGLONG left, slice, slept;

		status = STATUS_PENDING;
		// Cleared before the look: a wake after it stays set.
		if (listed)
			KeClearEvent(&w.event);
		// Under the lock, so a refusal another thread noted is seen, and
		// the ring's memory of refusals is not reset under us.
		child_lock(a, c);
		if (c->generation == generation && c->defined)
			child_look(a, c);
		if ((ULONG64)child_advance_completed(a, c) >= stamp)
			status = ruxnwddm_child_refused(c, stamp) ? STATUS_DEVICE_DATA_ERROR :
				 STATUS_SUCCESS;
		else if (c->generation != generation || !c->defined)
			status = STATUS_DEVICE_NOT_READY;
		ruxnwddm_unlock(&c->lock);
		if (status != STATUS_PENDING)
			break;

		if (timeout_ms == 0) {
			status = STATUS_TIMEOUT;
			break;
		}
		left = deadline - (LONGLONG)KeQueryInterruptTime();
		if (left <= 0) {
			status = STATUS_IO_TIMEOUT;
			break;
		}
		// Listed, then one more look before sleeping: no completion
		// between the look and the sleep goes unseen.
		if (!listed) {
			ruxnwddm_child_waiter_add(c, &w);
			listed = TRUE;
			continue;
		}
		slice = min(left, CHILD_RECHECK_MS * CHILD_TICKS_PER_MS);
		InterlockedIncrement64(&a->ring.stats.sleeps);
		if (ruxnwddm_child_sleep(&w, slice, &slept) && ruxnwddm_child_done(a, c, generation, stamp))
			ruxnwddm_child_wake_missed(a, FALSE, slept);
	}
	if (listed)
		ruxnwddm_child_waiter_remove(c, &w);
	return status;
}
