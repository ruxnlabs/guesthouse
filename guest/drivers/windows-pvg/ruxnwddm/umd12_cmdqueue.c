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

static void surf_rtv_publish_locked(UMD12_DEVICE *dev)
{
	LONG i, n = dev->surf_rtv_count;
	uintptr_t min_ptr = 0, max_ptr = 0;

	if (n > 0) {
		min_ptr = max_ptr = (uintptr_t)dev->surf_rtvs[0].cpu_ptr;
		for (i = 1; i < n; i++) {
			uintptr_t p = (uintptr_t)dev->surf_rtvs[i].cpu_ptr;

			if (p < min_ptr)
				min_ptr = p;
			if (p > max_ptr)
				max_ptr = p;
		}
	}
	umd12_surf_rtv_bounds_publish(&dev->surf_rtv_bounds, (uint32_t)n, min_ptr, max_ptr, dev->rtv_inc);
}

void umd12_surf_rtv_set(UMD12_DEVICE *dev, SIZE_T cpu_ptr, ULONG64 token)
{
	LONG i, n;
	BOOL inc_changed = FALSE;

	if (!dev || !cpu_ptr)
		return;
	if (!token) {
		struct umd12_surf_rtv_snap snap;

		umd12_surf_rtv_bounds_read(&dev->surf_rtv_bounds, &snap);
		if (!umd12_surf_rtv_may_hit(&snap, (uintptr_t)cpu_ptr))
			return;
	}
	AcquireSRWLockExclusive(&dev->surf_rtv_lock);
	if (!dev->rtv_inc && dev->inner) {
		dev->rtv_inc = ID3D12Device_GetDescriptorHandleIncrementSize(dev->inner,
									     D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
		inc_changed = dev->rtv_inc != 0;
	}
	n = dev->surf_rtv_count;
	for (i = 0; i < n; i++) {
		if (dev->surf_rtvs[i].cpu_ptr == cpu_ptr) {
			if (token) {
				dev->surf_rtvs[i].token = token;
				if (inc_changed)
					surf_rtv_publish_locked(dev);
			} else {
				dev->surf_rtvs[i] = dev->surf_rtvs[--n];
				dev->surf_rtv_count = n;
				surf_rtv_publish_locked(dev);
			}
			ReleaseSRWLockExclusive(&dev->surf_rtv_lock);
			return;
		}
	}
	if (token && n < UMD12_SURF_RTV_MAX) {
		dev->surf_rtvs[n].cpu_ptr = cpu_ptr;
		dev->surf_rtvs[n].token = token;
		dev->surf_rtv_count = n + 1;
		surf_rtv_publish_locked(dev);
	} else if (inc_changed) {
		surf_rtv_publish_locked(dev);
	}
	ReleaseSRWLockExclusive(&dev->surf_rtv_lock);
}

void umd12_surf_rtv_copy_simple(UMD12_DEVICE *dev, SIZE_T dst, SIZE_T src, UINT count)
{
	struct umd12_surf_rtv_snap snap;
	struct umd12_surf_rtv matched[UMD12_SURF_RTV_MAX];
	uintptr_t src_last;
	int overflow = 0;
	UINT i, inc, m = 0;
	LONG j;

	if (!dev || !count)
		return;
	umd12_surf_rtv_bounds_read(&dev->surf_rtv_bounds, &snap);
	inc = snap.rtv_inc;
	if (!inc || !umd12_surf_rtv_range_may_hit(&snap, (uintptr_t)src, count, inc, &src_last, &overflow))
		return;
	if (overflow) {
		for (i = 0; i < count; i++) {
			SIZE_T s = src + (SIZE_T)i * inc;
			ULONG64 tok = 0;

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
		return;
	}
	AcquireSRWLockShared(&dev->surf_rtv_lock);
	for (j = 0; j < dev->surf_rtv_count && m < UMD12_SURF_RTV_MAX; j++) {
		SIZE_T p = dev->surf_rtvs[j].cpu_ptr;

		if (p >= src && p <= (SIZE_T)src_last) {
			SIZE_T off = p - src;

			if (off % inc == 0) {
				matched[m].cpu_ptr = dst + off;
				matched[m].token = dev->surf_rtvs[j].token;
				m++;
			}
		}
	}
	ReleaseSRWLockShared(&dev->surf_rtv_lock);
	for (i = 0; i < m; i++)
		umd12_surf_rtv_set(dev, matched[i].cpu_ptr, matched[i].token);
}

void umd12_cl_note_rtv(UMD12_COMMAND_LIST *cl, SIZE_T cpu_ptr)
{
	UMD12_DEVICE *dev;
	struct umd12_surf_rtv_snap snap;
	ULONG64 tok = 0;
	LONG i;

	if (!cl || !cpu_ptr || !(dev = cl->dev))
		return;
	umd12_surf_rtv_bounds_read(&dev->surf_rtv_bounds, &snap);
	if (!umd12_surf_rtv_may_hit(&snap, (uintptr_t)cpu_ptr))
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
	UMD12_DEVICE *dev;
	struct umd12_surf_rtv_snap snap;
	UINT i;
	LONG j;

	if (!cl || !count || !rtvs || !(dev = cl->dev))
		return;
	umd12_surf_rtv_bounds_read(&dev->surf_rtv_bounds, &snap);
	if (!snap.count)
		return;
	if (single_handle) {
		SIZE_T first = (SIZE_T)rtvs[0].ptr;
		uintptr_t last;
		int overflow = 0;
		UINT inc = snap.rtv_inc;

		if (!first ||
		    !umd12_surf_rtv_range_may_hit(&snap, (uintptr_t)first, count, inc, &last, &overflow))
			return;
		if (overflow) {
			for (i = 0; i < count; i++)
				umd12_cl_note_rtv(cl, first + (SIZE_T)i * inc);
			return;
		}
		AcquireSRWLockShared(&dev->surf_rtv_lock);
		for (j = 0; j < dev->surf_rtv_count; j++) {
			SIZE_T p = dev->surf_rtvs[j].cpu_ptr;

			if (p >= first && p <= (SIZE_T)last &&
			    (count == 1 || (inc ? ((p - first) % inc == 0) : (p == first))))
				umd12_cl_note_write(cl, dev->surf_rtvs[j].token);
		}
		ReleaseSRWLockShared(&dev->surf_rtv_lock);
	} else {
		BOOL any = FALSE;

		for (i = 0; i < count; i++) {
			if (umd12_surf_rtv_may_hit(&snap, (uintptr_t)rtvs[i].ptr)) {
				any = TRUE;
				break;
			}
		}
		if (!any)
			return;
		AcquireSRWLockShared(&dev->surf_rtv_lock);
		for (i = 0; i < count; i++) {
			SIZE_T p = (SIZE_T)rtvs[i].ptr;

			if (!p)
				continue;
			for (j = 0; j < dev->surf_rtv_count; j++) {
				if (dev->surf_rtvs[j].cpu_ptr == p) {
					umd12_cl_note_write(cl, dev->surf_rtvs[j].token);
					break;
				}
			}
		}
		ReleaseSRWLockShared(&dev->surf_rtv_lock);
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
	InterlockedExchange(&q->unmarked_wait, 0);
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
	if (!presents && __atomic_load_n(&q->frame_cap.owed, __ATOMIC_ACQUIRE))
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
		if (cl->has_present && cl->lens.frame && lens_enabled(LENS_DEEP))
			lens_present(&cl->lens);
		for (j = 0; j < cl->release_token_count; j++)
			umd12_q_write_release(q, cl->release_tokens[j], mark_v ? mark_v : q->internal_value);
	}
	umd12_tell_removed(q->dev);
}

static ID3D12Fence *fence_ensure_inner(UMD12_COMMAND_QUEUE *q, UMD12_FENCE *f)
{
	UMD12_DEVICE *dev;
	ID3D12Fence *inner;

	if (!f)
		return NULL;
	inner = __atomic_load_n(&f->inner, __ATOMIC_ACQUIRE);
	if (inner)
		return inner;
	dev = f->dev ? f->dev : (q ? q->dev : NULL);
	if (!dev || !dev->inner)
		return NULL;
	umd12_lock(dev);
	inner = __atomic_load_n(&f->inner, __ATOMIC_RELAXED);
	if (!inner) {
		ID3D12Fence *made = NULL;

		if (SUCCEEDED(ID3D12Device_CreateFence(dev->inner, 0, D3D12_FENCE_FLAG_NONE,
						       &IID_ID3D12Fence, (void **)&made)) && made) {
			__atomic_store_n(&f->inner, made, __ATOMIC_RELEASE);
			inner = made;
		}
	}
	umd12_unlock(dev);
	return inner;
}

static BOOL fence_cpu_wait(ID3D12Fence *inner, UINT64 value)
{
	HANDLE ev;
	ULONGLONG start;
	HRESULT hr;

	if (ID3D12Fence_GetCompletedValue(inner) >= value)
		return TRUE;
	ev = CreateEventW(NULL, FALSE, FALSE, NULL);
	if (!ev)
		return ID3D12Fence_GetCompletedValue(inner) >= value;
	hr = ID3D12Fence_SetEventOnCompletion(inner, value, ev);
	if (SUCCEEDED(hr)) {
		start = GetTickCount64();
		while (ID3D12Fence_GetCompletedValue(inner) < value) {
			ULONGLONG elapsed = GetTickCount64() - start;

			if (elapsed >= 5000u)
				break;
			if (WaitForSingleObject(ev, (DWORD)(5000u - elapsed)) != WAIT_OBJECT_0)
				break;
		}
	}
	CloseHandle(ev);
	return SUCCEEDED(hr) && ID3D12Fence_GetCompletedValue(inner) >= value;
}

// The D3D12 runtime serializes command-queue DDI calls per queue, so q->inner,
// q->internal_value, and q->unmarked_wait do not race on a single queue.
// Different queues may signal or wait on the same UMD12_FENCE concurrently:
// f->inner uses acquire/release publication and f->inner_lock guards the
// GPU-signalled value ring and min/max bounds.
static void APIENTRY q_signal_fence12(D3D12DDI_HCOMMANDQUEUE hq, D3D12DDIARG_FENCE_OPERATION *op)
{
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;
	UMD12_FENCE *f = op ? op->Fence.pDrvPrivate : NULL;
	BOOL same_dev = (q && f && (!f->dev || f->dev == q->dev));
	ID3D12Fence *inner = NULL;
	BOOL inner_ok = FALSE;
	enum umd12_fence_signal_action act;

	umd12_count(UMD12_ST_SIGNALS, 1);
	if (op)
		op->PhysicalAdapterMask = 1;
	if (q && q->inner && q->async && op && same_dev) {
		inner = fence_ensure_inner(q, f);
		if (inner && SUCCEEDED(ID3D12CommandQueue_Signal(q->inner, inner, op->Value))) {
			AcquireSRWLockExclusive(&f->inner_lock);
			umd12_fence_ring_record(f->inner_values, &f->inner_value_head,
						&f->inner_value_count, &f->inner_min_signalled,
						&f->inner_evicted_max, &f->inner_signalled,
						op->Value);
			f->last_value = op->Value;
			ReleaseSRWLockExclusive(&f->inner_lock);
			inner_ok = TRUE;
		}
	}
	act = umd12_fence_choose_signal(q && q->async != NULL, inner_ok,
					q && InterlockedCompareExchange(&q->unmarked_wait, 0, 0) != 0);
	if (act == UMD12_FSIG_ASYNC_DONE) {
		if (q)
			umd12_tell_removed(q->dev);
		return;
	}
	if (act == UMD12_FSIG_ASYNC_MARK && umd12_async_mark(q)) {
		umd12_tell_removed(q->dev);
		return;
	}
	umd12_queue_drain(q);
	if (q)
		umd12_tell_removed(q->dev);
	if (f && op) {
		AcquireSRWLockExclusive(&f->inner_lock);
		f->last_value = op->Value;
		ReleaseSRWLockExclusive(&f->inner_lock);
	}
}

static void APIENTRY q_wait_fence12(D3D12DDI_HCOMMANDQUEUE hq, D3D12DDIARG_FENCE_OPERATION *op)
{
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;
	UMD12_FENCE *f = op ? op->Fence.pDrvPrivate : NULL;
	BOOL same_dev;
	ID3D12Fence *inner = NULL;
	BOOL gpu_signalled = FALSE;
	uint64_t completed = 0;
	enum umd12_fence_wait_action act;

	umd12_count(UMD12_ST_WAITS, 1);
	if (!op)
		return;
	op->PhysicalAdapterMask = 1;
	if (!q || !q->inner)
		return;
	same_dev = (!f || !f->dev || f->dev == q->dev);
	if (same_dev && f) {
		inner = __atomic_load_n(&f->inner, __ATOMIC_ACQUIRE);
		if (inner && op->Value) {
			uint64_t values[UMD12_FENCE_RING_SIZE];
			uint32_t count, n;
			uint64_t min_sig, evicted_max, max_sig;

			AcquireSRWLockShared(&f->inner_lock);
			count = f->inner_value_count;
			min_sig = f->inner_min_signalled;
			evicted_max = f->inner_evicted_max;
			max_sig = umd12_fence_load_u64(&f->inner_signalled);
			n = count < UMD12_FENCE_RING_SIZE ? count : UMD12_FENCE_RING_SIZE;
			if (n)
				umd_copy(values, f->inner_values, (SIZE_T)n * sizeof(values[0]));
			ReleaseSRWLockShared(&f->inner_lock);
			if (count)
				gpu_signalled = umd12_fence_value_gpu_signalled(values, count,
										min_sig, evicted_max,
										max_sig,
										op->Value) != 0;
		}
	}
	if (same_dev && inner && op->Value && gpu_signalled)
		completed = ID3D12Fence_GetCompletedValue(inner);
	act = umd12_fence_choose_wait(q->async != NULL, same_dev, inner != NULL,
				      op->Value, gpu_signalled, completed);
	if (act == UMD12_FWAIT_NOOP) {
		umd12_tell_removed(q->dev);
		return;
	}
	if (act == UMD12_FWAIT_GPU && SUCCEEDED(ID3D12CommandQueue_Wait(q->inner, inner, op->Value))) {
		InterlockedExchange(&q->unmarked_wait, 1);
		umd12_tell_removed(q->dev);
		return;
	}
	if (act == UMD12_FWAIT_CPU_WAIT && fence_cpu_wait(inner, op->Value)) {
		umd12_tell_removed(q->dev);
		return;
	}
	umd12_queue_drain(q);
	umd12_tell_removed(q->dev);
}

void umd12_fill_cmdqueue_core(D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 *f)
{
	f->pfnExecuteCommandLists = q_execute12;
	f->pfnSignalFence = q_signal_fence12;
	f->pfnWaitForFence = q_wait_fence12;
	umd12_fill_tiled_queue(f);
}
