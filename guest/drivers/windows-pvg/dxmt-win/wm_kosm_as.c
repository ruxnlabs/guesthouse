// SPDX-License-Identifier: MIT
//
// Kosmodrom 1.12 inline ray query (BLAS/TLAS storage, build, compute binding)
// and GPU-driven mesh draw range wiring for winemetal.dll.

#include "wm_kosm_enc_priv.h"
#include "wm_kosm_as.h"

#define KOSM_VER_1_12 ((KOSM_VERSION_MAJOR << 16) | 12u)

bool wm_kosm_has_ray_query(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();

	return dp && wm_kosm_version() >= KOSM_VER_1_12 &&
	       (dp->caps.features & KOSM_FEATURE_RAY_QUERY) != 0;
}

bool wm_kosm_has_mesh_range(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();

	return dp && wm_kosm_version() >= KOSM_VER_1_12 &&
	       (dp->caps.features & KOSM_FEATURE_MESH_RANGE) != 0;
}

bool wm_kosm_has_vk_split(void)
{
	const struct kosm_device_page *dp = wm_kosm_device_page();

	return dp && wm_kosm_version() >= KOSM_VER_1_12 &&
	       (dp->caps.features & KOSM_FEATURE_VK_SPLIT) != 0;
}

bool wm_kosm_query_as_sizes(uint32_t shape, uint32_t count,
			    uint64_t *result_bytes, uint64_t *scratch_bytes)
{
	struct kosm_query_geometry_sizes rec;
	uint32_t slot, serial, status = 0;
	uint64_t packed = 0;
	bool ok = false;

	if (!wm_kosm_has_ray_query())
		return false;
	slot = wm_kosm_alloc_id(true);
	if (!slot)
		return false;
	serial = wm_kosm_next_serial();
	if (wm_kosm_as_query_encode(&rec, shape, slot, serial, count) &&
	    wm_kosm_ring_write(&rec, sizeof(rec)) &&
	    wm_kosm_wait_value(slot, serial, &packed, &status) &&
	    status == KOSM_ERR_NONE)
		ok = wm_kosm_as_unpack_sizes(packed, result_bytes, scratch_bytes);
	wm_kosm_free_id(slot);
	return ok;
}

obj_handle_t wm_kosm_new_as(uint32_t bytes, uint64_t *gpu_resource_id_out, uint64_t *token_out)
{
	struct kosm_create_as_storage rec;
	uint32_t id = 0, token_slot = 0, serial, status = 0, tok_status = 0;
	uint64_t resource_id = 0, token = 0;
	obj_handle_t h = 0;

	if (!wm_kosm_has_ray_query() || !bytes)
		return 0;
	id = wm_kosm_alloc_id(true);
	if (!id)
		return 0;
	token_slot = wm_kosm_alloc_id(true);
	if (!token_slot) {
		wm_kosm_free_id(id);
		return 0;
	}
	serial = wm_kosm_next_serial();
	if (!wm_kosm_as_create_encode(&rec, id, serial, bytes, token_slot) ||
	    !wm_kosm_ring_write(&rec, sizeof(rec))) {
		wm_kosm_free_id(token_slot);
		wm_kosm_free_id(id);
		return 0;
	}
	if (!wm_kosm_wait_value(id, serial, &resource_id, &status) ||
	    status != KOSM_ERR_NONE || !resource_id) {
		wm_kosm_free_id(token_slot);
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	// Host writes token_slot before id with the same serial.
	if (!wm_kosm_wait_value(token_slot, serial, &token, &tok_status) ||
	    tok_status != KOSM_ERR_NONE) {
		wm_kosm_free_id(token_slot);
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	wm_kosm_free_id(token_slot);

	h = new_object(K_ACCEL_STRUCT);
	if (!h) {
		wm_kosm_defer_id_destroy(id, wm_kosm_last_commit());
		return 0;
	}
	objects[h].u.kosm.subkind = WK_ACCEL_STRUCT;
	objects[h].u.kosm.id = id;
	objects[h].u.kosm.owns_id = true;
	objects[h].u.kosm.size = bytes;
	objects[h].u.kosm.resource_id = resource_id;
	objects[h].u.kosm.as_token = token;
	objects[h].u.kosm.as_kind = WM_AS_KIND_UNBUILT;
	if (gpu_resource_id_out)
		*gpu_resource_id_out = resource_id;
	if (token_out)
		*token_out = token;
	return h;
}

bool wm_kosm_cb_build_as(obj_handle_t cmdbuf, obj_handle_t as_h,
			 uint32_t shape, uint32_t count, uint32_t opaque,
			 uint64_t input_gpu, uint64_t scratch_gpu, uint32_t scratch_bytes)
{
	struct wm_kosm_cb *cb = NULL;
	struct kosm_s_build_geometry rec, *dst;
	uint32_t as_id = 0;
	uint8_t want_kind = (shape == KOSM_AS_INSTANCES) ? WM_AS_KIND_TLAS : WM_AS_KIND_BLAS;
	uint8_t cur_kind = WM_AS_KIND_UNBUILT;
	bool ok = false;

	if (!wm_kosm_has_ray_query() || !wm_kosm_pin_cb(cmdbuf, &cb))
		return false;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->committed || cb->failed || cb->open_encoder)
		goto out;
	wm_obj_read_lock();
	{
		struct object *ao = get(as_h, K_ACCEL_STRUCT);

		if (ao && ao->u.kosm.subkind == WK_ACCEL_STRUCT) {
			as_id = ao->u.kosm.id;
			cur_kind = __atomic_load_n(&ao->u.kosm.as_kind, __ATOMIC_ACQUIRE);
		}
	}
	wm_obj_read_unlock();
	if (!as_id || (cur_kind != WM_AS_KIND_UNBUILT && cur_kind != want_kind))
		goto out;
	if (!wm_kosm_as_build_encode(&rec, as_id, shape, count, opaque,
				     input_gpu, scratch_gpu, scratch_bytes))
		goto out;
	dst = wm_kosm_stream_emit(cb, sizeof(*dst));
	if (!dst)
		goto out;
	*dst = rec;
	wm_obj_read_lock();
	{
		struct object *ao = get(as_h, K_ACCEL_STRUCT);

		if (ao && ao->u.kosm.subkind == WK_ACCEL_STRUCT && ao->u.kosm.id == as_id)
			__atomic_store_n(&ao->u.kosm.as_kind, want_kind, __ATOMIC_RELEASE);
	}
	wm_obj_read_unlock();
	cb->pending_for_render |= KOSM_MTL_STAGE_ALL;
	cb->pending_for_dispatch |= KOSM_MTL_STAGE_ALL;
	cb->pending_for_blit |= KOSM_MTL_STAGE_ALL;
	cb->fence_after_render = 0;
	cb->fence_after_dispatch = 0;
	cb->fence_after_blit = 0;
	cb->last_fence_id = 0;
	cb->has_non_empty_encoder = true;
	ok = true;
out:
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	return ok;
}

bool wm_kosm_enc_bind_as(obj_handle_t enc_h, uint32_t slot, obj_handle_t as_h)
{
	obj_handle_t cb_h = 0;
	struct wm_kosm_enc *e = NULL;
	struct kosm_s_bind_as rec, *dst;
	uint32_t as_id = 0;
	uint8_t cur_kind = WM_AS_KIND_UNBUILT;
	bool ok = false;

	if (!wm_kosm_has_ray_query() || !wm_kosm_cs_table() ||
	    !wm_kosm_pin_enc(enc_h, &cb_h, &e))
		return false;
	EnterCriticalSection(&e->cb->cb_lock);
	if (e->ended || e->kind != 2)
		goto out;
	wm_obj_read_lock();
	{
		struct object *ao = get(as_h, K_ACCEL_STRUCT);

		if (ao && ao->u.kosm.subkind == WK_ACCEL_STRUCT) {
			as_id = ao->u.kosm.id;
			cur_kind = __atomic_load_n(&ao->u.kosm.as_kind, __ATOMIC_ACQUIRE);
		}
	}
	wm_obj_read_unlock();
	if (!as_id || cur_kind != WM_AS_KIND_TLAS)
		goto out;
	if (!wm_kosm_as_bind_encode(&rec, slot, KOSM_ARG_MAX_BUFFERS,
				    wm_kosm_cs_table(), as_id))
		goto out;
	dst = wm_kosm_stream_emit_fixed(e->cb, sizeof(*dst));
	if (!dst)
		goto out;
	*dst = rec;
	if (slot < KOSM_ARG_MAX_BUFFERS)
		e->cs_bound_valid &= ~(1u << slot);
	e->cs_dirty = true;
	ok = true;
out:
	LeaveCriticalSection(&e->cb->cb_lock);
	NSObject_release(cb_h);
	NSObject_release(enc_h);
	return ok;
}

bool wm_kosm_cb_mesh_range_begin(obj_handle_t cmdbuf, uint64_t count_gpu_addr)
{
	struct wm_kosm_cb *cb = NULL;
	struct kosm_s_mesh_range rec, *dst;
	bool ok = false;

	if (!wm_kosm_has_mesh_range() || !wm_kosm_pin_cb(cmdbuf, &cb))
		return false;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->committed || cb->failed || cb->open_encoder || cb->in_mesh_range)
		goto out;
	if (!wm_kosm_mesh_range_encode(&rec, count_gpu_addr))
		goto out;
	dst = wm_kosm_stream_emit(cb, sizeof(*dst));
	if (!dst)
		goto out;
	*dst = rec;
	cb->in_mesh_range = true;
	ok = true;
out:
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	return ok;
}

bool wm_kosm_cb_mesh_range_next(obj_handle_t cmdbuf)
{
	struct wm_kosm_cb *cb = NULL;
	uint32_t *w;
	bool ok = false;

	if (!wm_kosm_has_mesh_range() || !wm_kosm_pin_cb(cmdbuf, &cb))
		return false;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->committed || cb->failed || cb->open_encoder || !cb->in_mesh_range)
		goto out;
	w = wm_kosm_stream_emit_fixed(cb, 4u);
	if (!w)
		goto out;
	*w = wm_kosm_mesh_next_hdr();
	cb->in_mesh_range = false;
	ok = true;
out:
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	return ok;
}

// Plain C linkage exports for ruxnumd.dll / DXMT callers (ARM64, ARM64EC, x86).

WINEMETAL_API bool RuxnKosmHasRayQuery(void)
{
	return wm_kosm_has_ray_query();
}

WINEMETAL_API bool RuxnKosmHasMeshRange(void)
{
	return wm_kosm_has_mesh_range();
}

WINEMETAL_API bool RuxnKosmHasVkSplit(void)
{
	return wm_kosm_has_vk_split();
}

WINEMETAL_API bool RuxnKosmQueryAsSizes(uint32_t shape, uint32_t count,
					uint64_t *result_bytes, uint64_t *scratch_bytes)
{
	bool ok;

	wm_kosm_lock();
	ok = wm_kosm_query_as_sizes(shape, count, result_bytes, scratch_bytes);
	LeaveCriticalSection(&lock);
	return ok;
}

WINEMETAL_API obj_handle_t RuxnKosmCreateAs(uint32_t bytes,
					    uint64_t *gpu_resource_id_out,
					    uint64_t *token_out)
{
	obj_handle_t h;

	wm_kosm_lock();
	h = wm_kosm_new_as(bytes, gpu_resource_id_out, token_out);
	LeaveCriticalSection(&lock);
	return h;
}

WINEMETAL_API bool RuxnKosmBuildAs(obj_handle_t cmdbuf, obj_handle_t as_h,
				   uint32_t shape, uint32_t count, uint32_t opaque,
				   uint64_t input_gpu, uint64_t scratch_gpu,
				   uint32_t scratch_bytes)
{
	return wm_kosm_cb_build_as(cmdbuf, as_h, shape, count, opaque,
				   input_gpu, scratch_gpu, scratch_bytes);
}

WINEMETAL_API bool RuxnKosmBindAs(obj_handle_t enc_h, uint32_t slot, obj_handle_t as_h)
{
	return wm_kosm_enc_bind_as(enc_h, slot, as_h);
}

WINEMETAL_API bool RuxnKosmMeshRangeBegin(obj_handle_t cmdbuf, uint64_t count_gpu_addr)
{
	return wm_kosm_cb_mesh_range_begin(cmdbuf, count_gpu_addr);
}

WINEMETAL_API bool RuxnKosmMeshRangeNext(obj_handle_t cmdbuf)
{
	return wm_kosm_cb_mesh_range_next(cmdbuf);
}
