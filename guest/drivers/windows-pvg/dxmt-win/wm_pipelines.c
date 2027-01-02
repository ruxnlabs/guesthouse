// SPDX-License-Identifier: MIT
//
// winemetal's samplers and depth states, libraries, functions, pipelines
// and events, which are Kosmodrom's (wm_kosm_state.c, wm_kosm_res.c).

#include "wm_internal.h"

// ---------------------------------------------------------------------
// States.

obj_handle_t MTLDevice_newSamplerState(obj_handle_t dev, struct WMTSamplerInfo *info)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_sampler(info);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newDepthStencilState(obj_handle_t dev, const struct WMTDepthStencilInfo *info)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_depth_stencil(info);
	LeaveCriticalSection(&lock);
	return h;
}

// ---------------------------------------------------------------------
// Libraries, functions and pipelines.

obj_handle_t DispatchData_alloc_init(uint64_t native_ptr, uint64_t length)
{
	obj_handle_t h;
	void *copy = length ? malloc(length) : NULL;

	CALLED();
	if (length && !copy)
		return 0;
	if (length)
		memcpy(copy, (const void *)(ULONG_PTR)native_ptr, length);
	// K_DATA never touches Kosmodrom state; new_data_object populates the
	// handle atomically under the leaf obj_lock without taking global lock.
	h = new_data_object(copy, length);
	if (!h)
		free(copy);
	return h;
}

uint32_t wm_persistent_max_groups(void)
{
	static int max_groups = -1;

	if (max_groups < 0) {
		char value[16];
		DWORD n = GetEnvironmentVariableA("RUXN_PERSISTENT_GROUPS", value, sizeof(value));

		if (n && n < sizeof(value)) {
			if (n == 1 && value[0] == '0') {
				max_groups = 0;
			} else {
				int v = atoi(value);

				if (v < 1)
					v = 1;
				if (v > 65535)
					v = 65535;
				max_groups = v;
			}
		} else {
			max_groups = 128;
		}
	}
	return (uint32_t)max_groups;
}

obj_handle_t MTLDevice_newLibrary(obj_handle_t dev, obj_handle_t data, obj_handle_t *err_out)
{
	struct wm_library_prep prep;
	const struct wm_library_prep *prepped = NULL;
	struct object *pinned;
	obj_handle_t h;

	CALLED();
	(void)dev;
	// Pin the immutable K_DATA buffer so hashing and metadata scanning run
	// outside global lock without racing against concurrent release.
	pinned = wm_obj_pin(data, K_DATA);
	if (pinned && pinned->u.data.length > 0 && pinned->u.data.length <= WM_MOST_LIBRARY) {
		wm_kosm_prep_library(pinned->u.data.data, (size_t)pinned->u.data.length, &prep);
		prepped = &prep;
	}
	wm_kosm_lock();
	h = wm_kosm_new_library_prepped(data, prepped, err_out);
	LeaveCriticalSection(&lock);
	if (pinned)
		NSObject_release(data);
	return h;
}

obj_handle_t MTLLibrary_newFunction(obj_handle_t library, const char *name)
{
	obj_handle_t h;

	CALLED();
	wm_kosm_lock();
	h = wm_kosm_new_function(library, name);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newComputePipelineState(obj_handle_t dev, const struct WMTComputePipelineInfo *info,
					       obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_compute_pipeline(info, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newRenderPipelineState(obj_handle_t dev, const struct WMTRenderPipelineInfo *info,
					      obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_render_pipeline(info, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

// ---------------------------------------------------------------------
// Events.

obj_handle_t MTLDevice_newSharedEvent(obj_handle_t dev)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_shared_event();
	LeaveCriticalSection(&lock);
	return h;
}

uint64_t MTLSharedEvent_signaledValue(obj_handle_t event)
{
	CALLED();
	return wm_kosm_shared_event_value(event);
}

void MTLSharedEvent_signalValue(obj_handle_t event, uint64_t value)
{
	CALLED();
	wm_kosm_lock();
	wm_kosm_shared_event_signal(event, value);
	LeaveCriticalSection(&lock);
}

bool MTLSharedEvent_waitUntilSignaledValue(obj_handle_t event, uint64_t value, uint64_t timeout)
{
	uint32_t slot = 0;
	uint64_t cur = 0;

	CALLED();
	if (!wm_kosm_shared_event_lookup(event, &slot, &cur))
		return false;
	if (cur >= value)
		return true;
	if (timeout == 0)
		return false;
	return wm_kosm_wait_event(slot, value, timeout);
}

void MTLSharedEvent_setWin32EventAtValue(obj_handle_t event, obj_handle_t listener, void *nt_event_handle,
					 uint64_t at_value)
{
	CALLED();
	(void)listener;
	wm_kosm_shared_event_bind_win32(event, nt_event_handle, at_value);
}

obj_handle_t SharedEventListener_create(void)
{
	obj_handle_t h;

	CALLED();
	EnterCriticalSection(&lock);
	h = new_object(K_LISTENER);
	LeaveCriticalSection(&lock);
	return h;
}

void SharedEventListener_start(obj_handle_t listener)
{
	CALLED();
	(void)listener;
}

void SharedEventListener_destroy(obj_handle_t listener)
{
	CALLED();
	(void)listener;
}

obj_handle_t MTLDevice_newEvent(obj_handle_t dev)
{
	CALLED();
	return MTLDevice_newSharedEvent(dev);
}

obj_handle_t MTLDevice_newFence(obj_handle_t dev)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_fence();
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLDevice_newMeshRenderPipelineState(obj_handle_t dev, const struct WMTMeshRenderPipelineInfo *info,
						  obj_handle_t *err_out)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	wm_kosm_lock();
	h = wm_kosm_new_mesh_render_pipeline(info, err_out);
	LeaveCriticalSection(&lock);
	return h;
}

bool RuxnKosmHasLogicOp(void)
{
	return wm_kosm_has_logic_op();
}

bool RuxnKosmHasMesh(void)
{
	return wm_kosm_has_mesh();
}

uint32_t RuxnKosmMultiDraw(void)
{
	return wm_kosm_multi_draw();
}

bool RuxnKosmHasTimestamps(void)
{
	return wm_kosm_has_timestamps();
}

uint64_t RuxnKosmTimestampFrequency(void)
{
	return wm_kosm_timestamp_frequency();
}

bool RuxnKosmClockCalibration(uint64_t *gpu_ts, uint64_t *cpu_qpc)
{
	return wm_kosm_clock_calibration(gpu_ts, cpu_qpc);
}

obj_handle_t RuxnNewCounterHeap(uint32_t count)
{
	obj_handle_t h;

	if (!wm_kosm_device_page())
		return 0;
	wm_kosm_lock();
	h = wm_kosm_new_counter_heap(count);
	LeaveCriticalSection(&lock);
	return h;
}

WINEMETAL_API bool RuxnKosmGetContextIdentity(uint32_t *ctx_index, uint32_t *open_serial,
					      uint32_t *helper_epoch, uint32_t *features)
{
	return wm_kosm_context_identity(ctx_index, open_serial, helper_epoch, features);
}

WINEMETAL_API uint64_t RuxnKosmLastCommit(void)
{
	return wm_kosm_last_commit();
}

WINEMETAL_API bool RuxnKosmGpuLost(void)
{
	return wm_kosm_gpu_lost();
}

WINEMETAL_API bool RuxnKosmQueueWaitCtx(uint32_t producer_ctx, uint32_t producer_queue,
					uint32_t producer_open_serial, uint64_t commit_no)
{
	bool ok;

	EnterCriticalSection(&lock);
	ok = wm_kosm_queue_wait_ctx(producer_ctx, producer_queue, producer_open_serial, commit_no);
	LeaveCriticalSection(&lock);
	return ok;
}

WINEMETAL_API bool RuxnKosmMarkSurfaceCommit(uint64_t surface_token, uint64_t commit_no)
{
	return wm_kosm_mark_surface_commit(surface_token, commit_no);
}

WINEMETAL_API void RuxnKosmSetSurfaceCommitNotify(wm_kosm_surface_commit_fn fn)
{
	wm_kosm_set_surface_commit_notify(fn);
}
