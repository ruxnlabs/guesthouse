// SPDX-License-Identifier: MIT
//
// WDDM Direct3D 12 queue submission and fence synchronization.

#include "umd12_trace.h"

// Track shared display surfaces written/released by a command list (umd_surfsync.c).
void umd12_cl_note_write(UMD12_COMMAND_LIST *cl, ULONG64 token)
{
	UINT i;

	if (!cl || !token)
		return;
	for (i = 0; i < cl->write_token_count; i++)
		if (cl->write_tokens[i] == token)
			return;
	if (cl->write_token_count < UMD12_CL_SYNC_MAX)
		cl->write_tokens[cl->write_token_count++] = token;
}

void umd12_cl_note_release(UMD12_COMMAND_LIST *cl, ULONG64 token)
{
	UINT i;

	if (!cl || !token)
		return;
	for (i = 0; i < cl->release_token_count; i++)
		if (cl->release_tokens[i] == token)
			return;
	if (cl->release_token_count < UMD12_CL_SYNC_MAX)
		cl->release_tokens[cl->release_token_count++] = token;
}

void umd12_cl_note_transition(UMD12_COMMAND_LIST *cl, const UMD12_RESOURCE *r,
			      D3D12_RESOURCE_STATES before, D3D12_RESOURCE_STATES after)
{
	if (!cl || !r || !r->surface_token)
		return;
	if (after & (D3D12_RESOURCE_STATE_RENDER_TARGET | D3D12_RESOURCE_STATE_COPY_DEST |
		     D3D12_RESOURCE_STATE_RESOLVE_DEST | D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
		umd12_cl_note_write(cl, r->surface_token);
	if (after == D3D12_RESOURCE_STATE_PRESENT && before != D3D12_RESOURCE_STATE_PRESENT)
		umd12_cl_note_release(cl, r->surface_token);
}

void umd12_surf_rtv_set(UMD12_DEVICE *dev, SIZE_T cpu_ptr, ULONG64 token)
{
	LONG i, n;

	if (!dev || !cpu_ptr)
		return;
	if (!token && !dev->surf_rtv_count)
		return;
	AcquireSRWLockExclusive(&dev->surf_rtv_lock);
	if (!dev->rtv_inc && dev->inner)
		dev->rtv_inc = ID3D12Device_GetDescriptorHandleIncrementSize(dev->inner,
									     D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
	n = dev->surf_rtv_count;
	for (i = 0; i < n; i++) {
		if (dev->surf_rtvs[i].cpu_ptr == cpu_ptr) {
			if (token) {
				dev->surf_rtvs[i].token = token;
			} else {
				dev->surf_rtvs[i] = dev->surf_rtvs[--n];
				dev->surf_rtv_count = n;
			}
			ReleaseSRWLockExclusive(&dev->surf_rtv_lock);
			return;
		}
	}
	if (token && n < UMD12_SURF_RTV_MAX) {
		dev->surf_rtvs[n].cpu_ptr = cpu_ptr;
		dev->surf_rtvs[n].token = token;
		dev->surf_rtv_count = n + 1;
	}
	ReleaseSRWLockExclusive(&dev->surf_rtv_lock);
}

void umd12_surf_rtv_copy_simple(UMD12_DEVICE *dev, SIZE_T dst, SIZE_T src, UINT count)
{
	UINT i;
	UINT inc;

	if (!dev || !count || !dev->surf_rtv_count)
		return;
	inc = dev->rtv_inc;
	if (!inc)
		return;
	for (i = 0; i < count; i++) {
		SIZE_T s = src + (SIZE_T)i * inc;
		ULONG64 tok = 0;
		LONG j;

		AcquireSRWLockShared(&dev->surf_rtv_lock);
		for (j = 0; j < dev->surf_rtv_count; j++) {
			if (dev->surf_rtvs[j].cpu_ptr == s) {
				tok = dev->surf_rtvs[j].token;
				break;
			}
		}
		ReleaseSRWLockShared(&dev->surf_rtv_lock);
		if (tok)
			umd12_surf_rtv_set(dev, dst + (SIZE_T)i * inc, tok);
	}
}

void umd12_cl_note_rtv(UMD12_COMMAND_LIST *cl, SIZE_T cpu_ptr)
{
	UMD12_DEVICE *dev;
	ULONG64 tok = 0;
	LONG i;

	if (!cl || !cpu_ptr || !(dev = cl->dev) || !dev->surf_rtv_count)
		return;
	AcquireSRWLockShared(&dev->surf_rtv_lock);
	for (i = 0; i < dev->surf_rtv_count; i++) {
		if (dev->surf_rtvs[i].cpu_ptr == cpu_ptr) {
			tok = dev->surf_rtvs[i].token;
			break;
		}
	}
	ReleaseSRWLockShared(&dev->surf_rtv_lock);
	if (tok)
		umd12_cl_note_write(cl, tok);
}

void umd12_cl_note_rtvs(UMD12_COMMAND_LIST *cl, UINT count, const D3D12DDI_CPU_DESCRIPTOR_HANDLE *rtvs,
			BOOL single_handle)
{
	UINT i;

	if (!cl || !count || !rtvs || !cl->dev || !cl->dev->surf_rtv_count)
		return;
	if (single_handle) {
		UINT inc = cl->dev->rtv_inc;

		for (i = 0; i < count; i++)
			umd12_cl_note_rtv(cl, (SIZE_T)rtvs[0].ptr + (SIZE_T)i * inc);
	} else {
		for (i = 0; i < count; i++)
			umd12_cl_note_rtv(cl, (SIZE_T)rtvs[i].ptr);
	}
}

void umd12_q_write_acquire(UMD12_COMMAND_QUEUE *q, ULONG64 token)
{
	UINT i;

	if (!q || !token)
		return;
	for (i = 0; i < q->active_write_count; i++) {
		if (q->active_writes[i] == token) {
			// A subsequent ExecuteCommandLists touching the same backbuffer
			// in the same frame needs its own GPU pending-commit hold so DWM
			// waits for this later commit too.
			if (umd_surfsync_write_rearm(token))
				q->active_write_holds[i]++;
			return;
		}
	}
	if (q->active_write_count >= UMD12_Q_SYNC_MAX)
		return;
	umd_surfsync_write_begin(token);
	q->active_writes[q->active_write_count] = token;
	q->active_write_holds[q->active_write_count] = 1;
	q->active_write_count++;
}

void umd12_q_write_release(UMD12_COMMAND_QUEUE *q, ULONG64 token, UINT64 mark_v)
{
	UINT i;

	if (!q || !token)
		return;
	for (i = 0; i < q->active_write_count; i++) {
		if (q->active_writes[i] == token) {
			UINT holds = q->active_write_holds[i];

			q->active_writes[i] = q->active_writes[--q->active_write_count];
			q->active_write_holds[i] = q->active_write_holds[q->active_write_count];
			while (holds--)
				umd12_async_release_write(q, token, mark_v);
			return;
		}
	}
}

void umd12_q_write_release_all(UMD12_COMMAND_QUEUE *q)
{
	UINT i;

	if (!q)
		return;
	for (i = 0; i < q->active_write_count; i++) {
		UINT holds = q->active_write_holds[i];

		while (holds--)
			umd_surfsync_write_end(q->active_writes[i]);
	}
	q->active_write_count = 0;
}

// Synchronous submissions and signals wait here. RUXNUMD_FRAME_STATS counts the time.
// FALSE: the work is not done and may never be, or nobody can tell. The device
// is removed then. The caller may hold its lock, so it is for the DDI call to
// tell the runtime (umd12_tell_removed).
BOOL umd12_queue_drain(UMD12_COMMAND_QUEUE *q)
{
	LARGE_INTEGER start = { 0 };
	UINT64 v;
	BOOL done;

	if (!q || !q->inner || !q->internal_fence || !q->internal_event)
		return TRUE;
	if (umd12_stats_on)
		QueryPerformanceCounter(&start);
	v = ++q->internal_value;
	done = SUCCEEDED(ID3D12CommandQueue_Signal(q->inner, q->internal_fence, v)) &&
	       umd12_async_wait(q, v, q->internal_event);
	if (!done && q->dev)
		umd12_set_removed(q->dev);
	if (umd12_stats_on) {
		LARGE_INTEGER end, f;

		QueryPerformanceCounter(&end);
		QueryPerformanceFrequency(&f);
		// MulDiv: no 64-bit division in the 32-bit build (no CRT helpers).
		umd12_count(UMD12_ST_DRAIN_US, (UINT)MulDiv((int)(end.QuadPart - start.QuadPart), 1000000,
							      (int)f.QuadPart));
	}
	return done;
}

// At a queue's destruction, before its kernel context goes. The runtime hears
// of a loss first: what the program still has in that context must not be
// signalled as done.
// FALSE: the process ends, and the queue must not be touched. The other threads
// are gone, maybe with a lock held, so nobody is left to wait for its work. The
// kernel takes back all of it.
BOOL umd12_queue_end(UMD12_COMMAND_QUEUE *q)
{
	if (umd_process_ending())
		return FALSE;
	umd12_queue_drain(q);
	umd12_q_write_release_all(q);
	umd12_tell_removed(q->dev);
	umd12_async_queue_stop(q);
	return TRUE;
}

static BOOL traced_execute(UMD12_COMMAND_QUEUE *q, UINT count, const D3D12DDI_HCOMMANDLIST *lists,
			   UMD12_COMMAND_LIST **cls)
{
	UINT i, n = 0;

	// Keep the original indices for tracing, including missing lists.
	for (i = 0; i < count; i++) {
		cls[i] = lists[i].pDrvPrivate;
		if (cls[i] && cls[i]->inner)
			n++;
	}
	umd12_count(UMD12_ST_LISTS, n);
	return umd12_tr_execute(q, count, cls);
}

static void APIENTRY q_execute12(D3D12DDI_HCOMMANDQUEUE hq, UINT count,
				 const D3D12DDI_HCOMMANDLIST *lists)
{
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;
	union {
		ID3D12CommandList *inner[64];
		UMD12_COMMAND_LIST *cls[64];
	} stack;
	void *heap = NULL;
	BOOL views, presents = FALSE;
	UINT i, j;
	UINT64 mark_v;

	if (!q || !q->inner || !count || !lists)
		return;
	// Nothing more for a GPU that does not end what it has.
	if (umd12_report_loss(q->dev)) {
		umd12_q_write_release_all(q);
		return;
	}
	for (i = 0; i < count; i++) {
		UMD12_COMMAND_LIST *cl = lists[i].pDrvPrivate;

		if (cl && cl->has_present) {
			presents = TRUE;
			break;
		}
	}
	if (!presents)
		umd_frame_cap_turn(&q->frame_cap);
	for (i = 0; i < count; i++) {
		UMD12_COMMAND_LIST *cl = lists[i].pDrvPrivate;

		if (!cl)
			continue;
		for (j = 0; j < cl->write_token_count; j++)
			umd12_q_write_acquire(q, cl->write_tokens[j]);
	}
	// DXMT starts a commit per ExecuteCommandLists. Preserve the whole
	// batch, borrowing the same scratch for the optional trace first.
	if (count > ARRAYSIZE(stack.inner)) {
		SIZE_T bytes;

		if (__builtin_mul_overflow(count, sizeof(stack.inner[0]), &bytes) || !(heap = umd_alloc(bytes))) {
			umd12_error(q->dev, E_OUTOFMEMORY, "umd12 ExecuteCommandLists scratch");
			return;
		}
	}
	umd12_count(UMD12_ST_EXECUTE, 1);
	views = umd12_views_on;
	if (!views || !traced_execute(q, count, lists, heap ? heap : stack.cls)) {
		ID3D12CommandList **inner = heap ? heap : stack.inner;
		UINT i, n = 0;

		for (i = 0; i < count; i++) {
			UMD12_COMMAND_LIST *cl = lists[i].pDrvPrivate;

			if (cl && cl->inner)
				inner[n++] = (ID3D12CommandList *)cl->inner;
		}
		if (!views)
			umd12_count(UMD12_ST_LISTS, n);
		if (n)
			ID3D12CommandQueue_ExecuteCommandLists(q->inner, n, inner);
	}
	if (heap)
		umd_free(heap);
	// The runtime signals its fences through the queue's kernel context,
	// which this work does not pass through: drained here, or, under
	// RUXNUMD_ASYNC_SUBMIT=1, marked in that context (umd12_async.c).
	mark_v = umd12_async_mark(q);
	if (!mark_v)
		umd12_queue_drain(q);
	for (i = 0; i < count; i++) {
		UMD12_COMMAND_LIST *cl = lists[i].pDrvPrivate;

		if (!cl)
			continue;
		for (j = 0; j < cl->release_token_count; j++)
			umd12_q_write_release(q, cl->release_tokens[j], mark_v ? mark_v : q->internal_value);
	}
	umd12_tell_removed(q->dev);
}

static void APIENTRY q_signal_fence12(D3D12DDI_HCOMMANDQUEUE hq, D3D12DDIARG_FENCE_OPERATION *op)
{
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;

	umd12_count(UMD12_ST_SIGNALS, 1);
	umd12_queue_drain(q);
	umd12_tell_removed(q->dev);
	if (op) {
		UMD12_FENCE *f = op->Fence.pDrvPrivate;

		if (f)
			f->last_value = op->Value;
		op->PhysicalAdapterMask = 1;
	}
}

// Nothing to wait for: all queues of a process share one Metal queue, which
// runs their work in the order of the calls. That meets every wait whose
// signal was handed over first. A wait for a signal still to come is NOT held:
// the runtime keeps it in the queue's kernel context, which the work here does
// not pass through, so work behind it runs too early.
// Whoever holds it back here: DXMT's queue then may no longer wait for the GPU
// in ExecuteCommandLists, as it does for ray tracing (d3d12_command_queue_rays.inc).
static void APIENTRY q_wait_fence12(D3D12DDI_HCOMMANDQUEUE hq, D3D12DDIARG_FENCE_OPERATION *op)
{
	UNREFERENCED_PARAMETER(hq);
	umd12_count(UMD12_ST_WAITS, 1);
	if (op)
		op->PhysicalAdapterMask = 1;
}

void umd12_fill_cmdqueue_core(D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 *f)
{
	f->pfnExecuteCommandLists = q_execute12;
	f->pfnSignalFence = q_signal_fence12;
	f->pfnWaitForFence = q_wait_fence12;
	umd12_fill_tiled_queue(f);
}
