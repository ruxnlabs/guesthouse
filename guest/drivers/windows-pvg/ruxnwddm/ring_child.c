// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Per-task child rings (ids 1..63): each open task gets a 64 KiB child ring
// so GPU submits and waits run concurrently without serializing against
// Ring 0 or starving dwm.exe. A refused command is handled as the Linux
// driver's pvg_child_look() does: see child_look() and ring_child_refusal.c.

#include "pvg_task.h"

#define CHILD_RECHECK_MS	20
#define CHILD_SPACE_MS		15000
#define CHILD_TICKS_PER_MS	10000LL
#define CHILD_MAX_WORDS		15000

static volatile ULONG *child_desc(RUXNWDDM_ADAPTER *a, ULONG id)
{
	return (volatile ULONG *)((volatile UCHAR *)a->ring.root.va +
				  RUXNWDDM_CHILD_DESC_AT + (id - 1) * RUXNWDDM_CHILD_DESC_BYTES);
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
		KeInitializeEvent(&c->wake, SynchronizationEvent, FALSE);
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
			KeSetEvent(&c->wake, IO_NO_INCREMENT, FALSE);
		}
	}
}

void ruxnwddm_children_irq(RUXNWDDM_ADAPTER *a)
{
	ULONG i;

	if (!a->ring.mem || !a->ring.root.va)
		return;
	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		RUXNWDDM_CHILD_RING *c = &a->ring.children[i];
		ULONG s;

		if (!c->defined)
			continue;
		s = a->ring.mem[i];
		if ((LONG)s != c->irq_stamp) {
			InterlockedExchange(&c->irq_stamp, (LONG)s);
			InterlockedExchange(&c->need_wake, 1);
		}
		if (child_desc(a, i)[2] != RUXNWDDM_CHILD_NO_FAULT) {
			InterlockedExchange(&c->faulted, 1);
			InterlockedExchange(&c->need_wake, 1);
		}
	}
}

void ruxnwddm_children_dpc(RUXNWDDM_ADAPTER *a)
{
	ULONG i;

	for (i = 1; i <= RUXNWDDM_CHILD_MAX_ID; i++) {
		RUXNWDDM_CHILD_RING *c = &a->ring.children[i];

		if (InterlockedExchange(&c->need_wake, 0))
			KeSetEvent(&c->wake, IO_NO_INCREMENT, FALSE);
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
	KeSetEvent(&c->wake, IO_NO_INCREMENT, FALSE);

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

	if (!c || words > CHILD_MAX_WORDS)
		return STATUS_INVALID_PARAMETER;

	for (;;) {
		ruxnwddm_lock(&c->lock);
		if (!a->ring.on || !c->defined) {
			ruxnwddm_unlock(&c->lock);
			return STATUS_DEVICE_NOT_READY;
		}
		child_look(a, c);
		if (child_has_room(a, c, length))
			break;
		ruxnwddm_unlock(&c->lock);

		{
			ULONG spins;

			for (spins = 0; spins < 40; spins++) {
				KeStallExecutionProcessor(10);
				if (!a->ring.on || !c->defined)
					break;
				if (child_has_room(a, c, length))
					break;
			}
			if (spins < 40)
				continue;
		}

		if ((LONGLONG)KeQueryInterruptTime() >= deadline)
			return STATUS_DEVICE_BUSY;
		{
			LARGE_INTEGER wait_slice;

			wait_slice.QuadPart = -1 * CHILD_TICKS_PER_MS;
			KeWaitForSingleObject(&c->wake, Executive, KernelMode, FALSE, &wait_slice);
		}
	}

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

NTSTATUS ruxnwddm_child_wait(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, LONG generation,
			     ULONG64 stamp, ULONG timeout_ms)
{
	LONGLONG deadline = (LONGLONG)KeQueryInterruptTime() + (LONGLONG)timeout_ms * CHILD_TICKS_PER_MS;

	if (!c || !stamp)
		return STATUS_SUCCESS;

	for (;;) {
		NTSTATUS status = STATUS_PENDING;
		LONGLONG left, slice;
		LARGE_INTEGER wait;

		// Under the lock, so a refusal another thread noted is seen, and
		// the ring's memory of refusals is not reset under us.
		ruxnwddm_lock(&c->lock);
		if (c->generation == generation && c->defined)
			child_look(a, c);
		if ((ULONG64)child_advance_completed(a, c) >= stamp)
			status = ruxnwddm_child_refused(c, stamp) ? STATUS_DEVICE_DATA_ERROR :
				 STATUS_SUCCESS;
		else if (c->generation != generation || !c->defined)
			status = STATUS_DEVICE_NOT_READY;
		ruxnwddm_unlock(&c->lock);
		if (status != STATUS_PENDING)
			return status;

		if (timeout_ms == 0)
			return STATUS_TIMEOUT;

		left = deadline - (LONGLONG)KeQueryInterruptTime();
		if (left <= 0)
			return STATUS_IO_TIMEOUT;
		slice = min(left, CHILD_RECHECK_MS * CHILD_TICKS_PER_MS);
		wait.QuadPart = -slice;
		KeWaitForSingleObject(&c->wake, Executive, KernelMode, FALSE, &wait);
	}
}
