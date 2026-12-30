// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Kosmodrom wait, fence, and Win32 KEVENT notification helpers for ruxnwddm.

#include "pvg_kosm.h"

#define POOL_TAG_BIND	'bxuR'

typedef struct _KOSM_WAITER {
	LIST_ENTRY link;
	KEVENT event;
	ULONG what;
	ULONG index;
	ULONG64 value;
} KOSM_WAITER;

static const ULONG wait_kinds[KOSM_WAIT_KINDS] = {
	KOSM_WAIT_QUEUE, KOSM_WAIT_EVENT, KOSM_WAIT_COMPL, KOSM_WAIT_VALUE, KOSM_WAIT_CONSUMED,
};

void kosm_ctx_wait_bits_locked(RUXNWDDM_KOSM_CTX *ctx)
{
	ULONG bits = 0, i;

	if (ctx->bind_queue_count)
		bits |= KOSM_WAIT_QUEUE;
	if (ctx->bind_event_count)
		bits |= KOSM_WAIT_EVENT;
	for (i = 0; i < KOSM_WAIT_KINDS; i++) {
		if (ctx->waiters[i])
			bits |= wait_kinds[i];
	}
	if (ctx->reaping)
		bits |= KOSM_WAIT_CLOSE;
	*(volatile ULONG *)&ctx->kosm->kb->ctx_wait[ctx->index] = bits;
}

// 1 = satisfied, 0 = pending, -1 = helper gone, -2 = context refused/lost.
static LONG check_cond(RUXNWDDM_KOSM_CTX *ctx, ULONG what, ULONG index,
		       ULONG64 value, ULONG64 *seen)
{
	ULONG kstate;

	if (*(volatile BOOLEAN *)&ctx->closed || kosm_helper_gone(ctx->kosm))
		return -1;
	kstate = *(volatile ULONG *)&ctx->kctx->state;
	if (kstate == KOSM_STATE_REFUSED || kstate == KOSM_STATE_LOST ||
	    *(volatile ULONG *)&ctx->hdr->state == KOSM_STATE_LOST)
		return -2;

	switch (what) {
	case KOSM_WAIT_QUEUE:
		*seen = *(volatile ULONG64 *)&ctx->kctx->completed[index];
		return *seen >= value ? 1 : 0;
	case KOSM_WAIT_EVENT:
		*seen = *(volatile ULONG64 *)((PUCHAR)ctx->hdr + ctx->events_offset + 8ULL * index);
		return *seen >= value ? 1 : 0;
	case KOSM_WAIT_VALUE:
		*seen = *(volatile ULONG64 *)&ctx->kctx->values_seq;
		return *seen > value ? 1 : 0;
	case KOSM_WAIT_CONSUMED:
		*seen = *(volatile ULONG64 *)&ctx->kctx->consumed;
		return *seen >= value ? 1 : 0;
	default:
		*seen = *(volatile ULONG64 *)&ctx->hdr->compl_head;
		return *seen > value ? 1 : 0;
	}
}

static NTSTATUS cond_to_status(LONG r)
{
	if (r == 1)
		return STATUS_SUCCESS;
	if (r == -1)
		return STATUS_DEVICE_REMOVED;
	if (r == -2)
		return STATUS_DEVICE_DATA_ERROR;
	return STATUS_TIMEOUT;
}

void kosm_ctx_wake(RUXNWDDM_KOSM_CTX *ctx, BOOLEAN force_error)
{
	PLIST_ENTRY link, next;
	ULONG before_q, before_e;
	KIRQL irql;

	KeAcquireSpinLock(&ctx->wait_lock, &irql);
	before_q = ctx->bind_queue_count;
	before_e = ctx->bind_event_count;
	for (link = ctx->binds.Flink; link != &ctx->binds; link = next) {
		RUXNWDDM_KOSM_BIND *b = CONTAINING_RECORD(link, RUXNWDDM_KOSM_BIND, link);
		ULONG64 seen = 0;
		LONG r = force_error ? -1 : check_cond(ctx, b->what, b->index, b->value, &seen);

		next = link->Flink;
		if (r == 0)
			continue;
		RemoveEntryList(link);
		if (b->what == KOSM_WAIT_QUEUE)
			ctx->bind_queue_count--;
		else
			ctx->bind_event_count--;
		KeSetEvent(b->event, IO_NO_INCREMENT, FALSE);
		ObDereferenceObject(b->event);
		ExFreePoolWithTag(b, POOL_TAG_BIND);
		kosm_count_add(ctx->kosm, &ctx->kosm->counts.event_signalled, 1);
	}
	if (ctx->bind_queue_count != before_q || ctx->bind_event_count != before_e)
		kosm_ctx_wait_bits_locked(ctx);
	for (link = ctx->waiter_list.Flink; link != &ctx->waiter_list; link = link->Flink) {
		KOSM_WAITER *w = CONTAINING_RECORD(link, KOSM_WAITER, link);
		ULONG64 seen = 0;

		if (force_error || check_cond(ctx, w->what, w->index, w->value, &seen) != 0)
			KeSetEvent(&w->event, IO_NO_INCREMENT, FALSE);
	}
	KeReleaseSpinLock(&ctx->wait_lock, irql);
}

NTSTATUS kosm_wait_escape(RUXNWDDM_KOSM_CTX *ctx, struct ruxnwddm_escape_kosm_wait *req)
{
	RUXNWDDM_KOSM *kosm = ctx->kosm;
	KOSM_WAITER waiter;
	ULONG slot;
	ULONG64 seen = 0;
	LONGLONG now_100ns, end_100ns, ticks;
	LONG r;
	KIRQL irql;

	for (slot = 0; slot < KOSM_WAIT_KINDS && wait_kinds[slot] != req->what; slot++)
		;
	if (slot == KOSM_WAIT_KINDS ||
	    (req->what == KOSM_WAIT_QUEUE && req->index >= ctx->queues) ||
	    (req->what == KOSM_WAIT_EVENT && req->index >= ctx->events_count))
		return STATUS_INVALID_PARAMETER;

	kosm_count_add(kosm, &kosm->counts.waits, 1);
	r = check_cond(ctx, req->what, req->index, req->value, &seen);
	if (r != 0 || req->timeout_ns <= 0) {
		req->seen = seen;
		if (r == 0)
			kosm_count_add(kosm, &kosm->counts.timeouts, 1);
		return cond_to_status(r);
	}

	ticks = (req->timeout_ns + 99LL) / 100LL;
	if (ticks < 1LL)
		ticks = 1LL;
	end_100ns = (LONGLONG)KeQueryInterruptTime() + ticks;

	KeInitializeEvent(&waiter.event, NotificationEvent, FALSE);
	waiter.what = req->what;
	waiter.index = req->index;
	waiter.value = req->value;
	KeAcquireSpinLock(&ctx->wait_lock, &irql);
	ctx->waiters[slot]++;
	InsertTailList(&ctx->waiter_list, &waiter.link);
	kosm_ctx_wait_bits_locked(ctx);
	KeReleaseSpinLock(&ctx->wait_lock, irql);

	kosm_count_add(kosm, &kosm->counts.slept, 1);
	for (;;) {
		LARGE_INTEGER rem;

		KeClearEvent(&waiter.event);
		KeMemoryBarrier();
		r = check_cond(ctx, req->what, req->index, req->value, &seen);
		if (r != 0 || *(volatile BOOLEAN *)&ctx->closed) {
			if (r == 0 && *(volatile BOOLEAN *)&ctx->closed)
				r = -1;
			break;
		}
		now_100ns = (LONGLONG)KeQueryInterruptTime();
		if (now_100ns >= end_100ns) {
			r = 0;
			break;
		}
		rem.QuadPart = -(end_100ns - now_100ns);
		KeWaitForSingleObject(&waiter.event, Executive, KernelMode, FALSE, &rem);
	}

	KeAcquireSpinLock(&ctx->wait_lock, &irql);
	RemoveEntryList(&waiter.link);
	ctx->waiters[slot]--;
	kosm_ctx_wait_bits_locked(ctx);
	KeReleaseSpinLock(&ctx->wait_lock, irql);

	req->seen = seen;
	if (r == 0)
		kosm_count_add(kosm, &kosm->counts.timeouts, 1);
	return cond_to_status(r);
}

NTSTATUS kosm_event_bind_escape(RUXNWDDM_KOSM_CTX *ctx,
				struct ruxnwddm_escape_kosm_event_bind *req)
{
	PKEVENT kevt = NULL;
	RUXNWDDM_KOSM_BIND *bind;
	ULONG64 seen = 0;
	LONG r;
	NTSTATUS st;
	KIRQL irql;

	if ((req->what != KOSM_WAIT_QUEUE && req->what != KOSM_WAIT_EVENT) ||
	    !req->event_handle ||
	    (req->what == KOSM_WAIT_QUEUE && req->index >= ctx->queues) ||
	    (req->what == KOSM_WAIT_EVENT && req->index >= ctx->events_count))
		return STATUS_INVALID_PARAMETER;

	st = ObReferenceObjectByHandle((HANDLE)(ULONG_PTR)req->event_handle, EVENT_MODIFY_STATE,
				       *ExEventObjectType, UserMode, (PVOID *)&kevt, NULL);
	if (!NT_SUCCESS(st))
		return st;

	r = check_cond(ctx, req->what, req->index, req->value, &seen);
	if (r != 0) {
		KeSetEvent(kevt, IO_NO_INCREMENT, FALSE);
		ObDereferenceObject(kevt);
		kosm_count_add(ctx->kosm, &ctx->kosm->counts.event_signalled, 1);
		return cond_to_status(r);
	}

	bind = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*bind), POOL_TAG_BIND);
	if (!bind) {
		ObDereferenceObject(kevt);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	bind->event = kevt;
	bind->what = req->what;
	bind->index = req->index;
	bind->value = req->value;

	KeAcquireSpinLock(&ctx->wait_lock, &irql);
	InsertTailList(&ctx->binds, &bind->link);
	if (req->what == KOSM_WAIT_QUEUE)
		ctx->bind_queue_count++;
	else
		ctx->bind_event_count++;
	kosm_ctx_wait_bits_locked(ctx);
	KeReleaseSpinLock(&ctx->wait_lock, irql);
	kosm_count_add(ctx->kosm, &ctx->kosm->counts.event_binds, 1);

	KeMemoryBarrier();
	if (check_cond(ctx, req->what, req->index, req->value, &seen) != 0)
		kosm_ctx_wake(ctx, FALSE);
	return STATUS_SUCCESS;
}

// Sweep any open Kosmodrom contexts belonging to an exiting process so a
// force-killed mid-frame guest always sends KOSM_OP_K_CTX_CLOSE to the host.
void kosm_close_process_contexts(RUXNWDDM_ADAPTER *a, PEPROCESS process)
{
	RUXNWDDM_KOSM *kosm = a ? a->kosm : NULL;
	ULONG i;

	if (!kosm || !process)
		return;
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		RUXNWDDM_KOSM_CTX *ctx = NULL;
		KIRQL irql;

		KeAcquireSpinLock(&kosm->ctx_lock, &irql);
		if (kosm->ctx[i] && kosm->ctx[i]->process == process) {
			ctx = kosm->ctx[i];
			kosm_ctx_hold(ctx);
		}
		KeReleaseSpinLock(&kosm->ctx_lock, irql);
		if (ctx) {
			kosm_ctx_close_now(ctx);
			kosm_ctx_drop(ctx);
		}
	}
}

// On TDR recovery (ResetFromTimeout / ResetEngine), wake any blocked context
// waiters, poke the host doorbell, and schedule the reaper.
void kosm_wake_stuck_contexts(RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_KOSM *kosm = a ? a->kosm : NULL;
	KIRQL irql;
	ULONG i;

	if (!kosm || kosm->stopping)
		return;
	KeAcquireSpinLock(&kosm->ctx_lock, &irql);
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		if (kosm->ctx[i])
			kosm_ctx_wake(kosm->ctx[i], FALSE);
	}
	KeReleaseSpinLock(&kosm->ctx_lock, irql);
	kosm_ring_doorbell(kosm);
	kosm_reap_schedule(kosm);
}
