// SPDX-License-Identifier: MIT
// DXMT records each AS operation in a dedicated compute pass. The header,
// repacked vertices and TLAS instances are all written on the GPU at replay.
#include "wm_kosm_enc_priv.h"
#include "wm_kosm_rt.h"

enum rt_kernel { RT_PREPARE, RT_REPACK, RT_SIZE, RT_CAPTURE, RT_COPY, RT_EXPORT, RT_CAPTURE_BATCH, RT_COUNT };

// Between cb->cb_lock and winemetal's lock.
static SRWLOCK rt_encoding = SRWLOCK_INIT;

static uint32_t pipeline(enum rt_kernel kernel)
{
	static const char *names[] = {"ruxn_rt_prepare", "ruxn_rt_repack", "ruxn_rt_size",
				      "ruxn_rt_capture", "ruxn_rt_copy", "ruxn_rt_export",
				      "ruxn_rt_capture_batch"};
	static uint32_t cache[RT_COUNT];
	if (cache[kernel])
		return cache[kernel];
	uint32_t fn = wm_kosm_helper_function(names[kernel]);
	if (!fn)
		return 0;
	struct kosm_create_compute_pipeline r = {
		.hdr = KOSM_HDR(KOSM_OP_CREATE_COMPUTE_PIPELINE, KOSM_WORDS(r), 0),
		.id = wm_kosm_alloc_id(false), .function = fn, .max_threads = 32,
	};
	if (!r.id || !wm_kosm_ring_write(&r, sizeof(r))) {
		wm_kosm_free_id(r.id);
		return 0;
	}
	return cache[kernel] = r.id;
}

static bool dispatch(struct wm_kosm_enc *e, enum rt_kernel kernel, const void *params,
		     uint32_t length, uint32_t count)
{
	uint32_t id = pipeline(kernel);
	uint64_t gpu;
	if (!id || !count || !wm_kosm_alloc_inline_bytes(e->cb, params, length, &gpu))
		return false;
	wm_kosm_stream_emit_obj(e->cb, KOSM_OP_S_COMPUTE_PIPELINE, id);
	wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), 0, gpu);
	wm_kosm_emit_set_table(e, KOSM_OP_S_COMPUTE_TABLE, 0, wm_kosm_cs_table());
	struct kosm_s_dispatch *r = wm_kosm_stream_emit_fixed(e->cb, sizeof(*r));
	if (!r)
		return false;
	*r = (struct kosm_s_dispatch){
		.hdr = KOSM_HDR(KOSM_OP_S_DISPATCH, KOSM_WORDS(*r), 0),
		.grid = {count, 1, 1}, .local = {32, 1, 1},
	};
	return true;
}

static uint32_t instances(const struct wm_rt_storage *s)
{
	return s->type == KOSM_AS2_TOP ? s->count : 0;
}

static bool prepare(struct wm_kosm_enc *e, const struct wm_rt_storage *s,
		    const struct pvg_rt_command *cmd, bool copy)
{
	// RTParams in helpers/ruxn_dxr.metal. A BLAS needs only the header.
	uint32_t count = instances(s);
	struct {
		uint64_t dst, src, instances, token, resource_id, size;
		uint32_t type, count, pointers, copy;
	} p = {s->va, copy ? cmd->src : cmd->inputs.instances, cmd->scratch,
	       s->token, s->resource_id, s->size, s->type, count, cmd->inputs.pointers,
	       cmd->operation == PVG_RT_DESERIALIZE ? 2u : (uint32_t)copy};
	_Static_assert(sizeof(p) == 64, "RTParams");
	return dispatch(e, RT_PREPARE, &p, sizeof(p), count ? count : 1);
}

static bool repack(struct wm_kosm_enc *e, const struct pvg_rt_geometry *input,
		   const struct kosm_as_geometry *g)
{
	struct {
		uint64_t src, dst;
		uint32_t count, stride, bytes, pad;
	} p = {input->input, kosm_u64_get(g->input), input->vertices, (uint32_t)input->stride, g->stride, 0};
	_Static_assert(sizeof(p) == 32, "RTRepack");
	return dispatch(e, RT_REPACK, &p, sizeof(p), input->vertices);
}

struct rt_capture {
	uint64_t base, desc, payload, src, indices, transform;
	uint32_t count, stride, bytes, dst_stride, format, index_bytes, flags, vertices;
};

#define RT_BATCH 32u
struct rt_batch {
	struct kosm_ref ref;
	struct kosm_as_geometry *geometries;
	struct rt_capture captures[RT_BATCH];
	struct kosm_s_build_as2 builds[RT_BATCH];
	uint32_t index;
};

static bool capture(struct wm_kosm_enc *e, struct rt_batch *batch, uint64_t base, uint64_t offset, uint32_t i,
		    const struct pvg_rt_geometry *in, uint32_t primitives)
{
	uint32_t count = primitives * (in->boxes ? 1u : 3u);
	struct rt_capture p = {
		base, sizeof(struct kosm_as_header) + (uint64_t)WM_RT_DESC_BYTES * i, offset,
		in->input, in->indices, count ? in->transform : 0, count, (uint32_t)in->stride,
		in->boxes ? 24 : wm_rt_format(in->format).size, wm_rt_capture_stride(in), in->format,
		in->index_format == PVG_RT_R32_UINT ? 4u : in->index_format == PVG_RT_R16_UINT ? 2u : 0u,
		in->flags, in->vertices,
	};
	_Static_assert(sizeof(p) == 80, "RTCapture");
	if (batch) {
		batch->captures[batch->index] = p;
		return count <= 32;
	}
	return dispatch(e, RT_CAPTURE, &p, sizeof(p), count ? count : 1);
}

static bool copy_bytes(struct wm_kosm_enc *e, uint64_t dst, uint64_t src, uint64_t bytes)
{
	uint64_t p[] = {dst, src, bytes / 8};
	return !bytes || (!(bytes & 7) && p[2] <= UINT32_MAX && dispatch(e, RT_COPY, p, sizeof(p), (uint32_t)p[2]));
}

static bool build(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd, struct rt_batch *batch)
{
	const struct pvg_rt_inputs *in = &cmd->inputs;
	struct wm_rt_plan plan;
	uint64_t sizes[3];
	bool update = (in->flags & PVG_RT_PERFORM_UPDATE) != 0;
	struct wm_rt_storage *src = update ? wm_rt_lookup(cmd->src_buffer, cmd->src) : NULL;
	if (!wm_rt_query(in, &plan, sizes))
		return false;
	if (update && (!src || src->type != plan.type || src->flags != plan.flags ||
		       src->count != plan.count || !(src->flags & KOSM_AS2_ALLOW_UPDATE)))
		return false;
	uint32_t cost = !in->top && in->count ? in->count : 1;
	if (cost > KOSM_AS2_COMMIT_GEOMETRIES_MOST - e->cb->as_geometries)
		return false;

	struct kosm_ref ref = {0};
	struct kosm_as_geometry *g = NULL;
	if (batch) {
		g = batch->geometries + batch->index;
		ref = batch->ref;
		ref.offset += batch->index * sizeof(*g);
	} else if (!in->top && in->count) {
		g = wm_kosm_alloc_geometry(e->cb, in->count * sizeof(*g), &ref);
		if (!g)
			return false;
	}
	if (!wm_rt_plan(wm_rt_caps(), in, g, false, cmd->scratch, &plan))
		return false;
	uint64_t scratch = sizes[update ? 2 : 1];
	if (scratch && (scratch > UINT64_MAX - plan.preparation ||
			!wm_rt_range(cmd->scratch, plan.preparation + scratch, KOSM_AS2_SCRATCH_ALIGN)))
		return false;
	uint64_t size = update ? src->size : sizes[0] > plan.header ? sizes[0] : plan.header;
	if (size < plan.header)
		return false;
	struct wm_rt_storage *dst = wm_rt_allocate(e->cb, cmd->dst_buffer, cmd->dst, size,
						     update ? src->span : size, plan.type, src);
	if (!dst)
		return false;
	wm_rt_forget_size(dst);
	dst->flags = plan.flags;
	dst->count = plan.count;
	dst->retained = plan.header;
	if (!wm_rt_capture_shape(dst, in))
		return false;
	// An in-place BLAS refit preserves the header's token, resource ID,
	// size and type. Unlike a TLAS, it has no instance data to translate.
	bool write_header = in->top || dst != src;
	if (write_header && !prepare(e, dst, cmd, false))
		return false;
	uint64_t offset = sizeof(struct kosm_as_header) + (uint64_t)WM_RT_DESC_BYTES * in->count;
	for (uint32_t i = 0; g && i < in->count; i++) {
		const struct pvg_rt_geometry *input = &in->geometries[i];
		if (!capture(e, batch, cmd->dst, offset, i, input, g[i].primitives))
			return false;
		offset += wm_rt_capture_bytes(input, g[i].primitives);
		if (g[i].primitives && kosm_u64_get(g[i].input) != in->geometries[i].input &&
		    !repack(e, &in->geometries[i], &g[i]))
			return false;
	}
	if (!batch && (write_header || plan.preparation || g))
		wm_kosm_emit_barrier(e->cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_AS);
	struct kosm_s_build_as2 *r = batch ? &batch->builds[batch->index] : wm_kosm_stream_emit_fixed(e->cb, sizeof(*r));
	if (!r)
		return false;
	*r = (struct kosm_s_build_as2){
		.hdr = KOSM_HDR(KOSM_OP_S_BUILD_AS2, KOSM_WORDS(*r), update ? KOSM_AS2_UPDATE : KOSM_AS2_BUILD),
		.dst = dst->id, .src = src ? src->id : 0, .type = plan.type, .flags = plan.flags,
		.count = plan.count, .geometries = ref,
		.instances = kosm_u64_make(in->top && in->count ? cmd->scratch : 0),
		.scratch = kosm_u64_make(scratch ? cmd->scratch + plan.preparation : 0),
		.scratch_bytes = kosm_u64_make(scratch),
	};
	e->cb->as_geometries += cost;
	return true;
}

static bool copy_structure(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd)
{
	struct wm_rt_storage *src = wm_rt_lookup(cmd->src_buffer, cmd->src);
	bool compact = cmd->operation == PVG_RT_COMPACT;
	if (!src || cmd->src == cmd->dst || (compact && !(src->flags & KOSM_AS2_ALLOW_COMPACTION)))
		return false;
	// CLONE needs the full source size on Metal, even if an earlier
	// COMPACT went to a pool before its smaller size was known. The
	// application buffer only holds the retained header and captured data.
	uint64_t size = src->size;
	uint64_t span = src->span;
	if (compact) {
		struct object *o = get(cmd->dst_buffer, K_BUFFER);
		if (!o)
			return false;
		uint64_t offset = cmd->dst - o->u.kosm.gpu_address;
		if (offset >= o->u.kosm.size)
			return false;
		uint64_t known = wm_rt_completed_size(src);
		span = known ? known : src->retained;
		if (known)
			size = known;
		else if (o->u.kosm.size - offset < size)
			size = o->u.kosm.size - offset;
	}
	if (size < src->retained)
		return false;
	struct wm_rt_storage *dst = wm_rt_allocate(e->cb, cmd->dst_buffer, cmd->dst, size, span, src->type, src);
	if (!dst)
		return false;
	wm_rt_forget_size(dst);
	dst->retained = src->retained;
	wm_rt_share_shape(dst, src);
	if (src->type == KOSM_AS2_BOTTOM && !copy_bytes(e, cmd->dst + 64, cmd->src + 64, src->retained - 64))
		return false;
	dst->flags = src->flags;
	dst->count = src->count;
	if (!prepare(e, dst, cmd, true))
		return false;
	struct kosm_s_copy_as *r = wm_kosm_stream_emit_fixed(e->cb, sizeof(*r));
	if (!r)
		return false;
	*r = (struct kosm_s_copy_as){
		.hdr = KOSM_HDR(KOSM_OP_S_COPY_AS, KOSM_WORDS(*r), compact ? KOSM_AS2_COMPACT : KOSM_AS2_CLONE),
		.src = src->id, .dst = dst->id,
	};
	return true;
}

static bool export_structure(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd)
{
	struct wm_rt_storage *s = wm_rt_lookup(cmd->src_buffer, cmd->src);
	struct object *o = get(cmd->dst_buffer, K_BUFFER);
	bool serial = cmd->operation == PVG_RT_SERIALIZE;
	if (!s || !s->shape || !o || cmd->src == cmd->dst)
		return false;
	uint64_t bytes = wm_rt_export_bytes(s, serial);
	struct wm_kosm_obj *k = &o->u.kosm;
	uint64_t off = cmd->dst - k->gpu_address;
	if (!wm_rt_range(cmd->dst, bytes, 256) || off > k->size || bytes > k->size - off)
		return false;
	uint64_t result = 0;
	if (serial) {
		// Deserialization rebuilds the deindexed geometry. Its prebuild
		// requirement can differ from that of the original compacted AS.
		struct pvg_rt_inputs in = {.top = s->type == KOSM_AS2_TOP, .flags = s->flags,
			.count = s->count, .geometries = s->shape->geometries};
		struct wm_rt_plan plan;
		uint64_t sizes[3];
		if (!wm_rt_query(&in, &plan, sizes))
			return false;
		result = sizes[0] > plan.header ? sizes[0] : plan.header;
	}
	uint64_t offset = wm_rt_payload_offset(s);
	struct {
		uint64_t dst, src, id[4], bytes, result, words;
		uint32_t count, type, flags, serial;
	} p = {cmd->dst, s->va + offset, PVG_RT_SERIAL_ID, bytes, result, (s->retained - offset) / 8,
	       s->count, s->type, s->flags, serial};
	_Static_assert(sizeof(p) == 88, "RTExport");
	if (p.words > UINT32_MAX || !dispatch(e, RT_EXPORT, &p, sizeof(p), p.words ? (uint32_t)p.words : 1))
		return false;
	return !serial || wm_rt_store_blob(cmd->dst_buffer, cmd->dst, s);
}

static bool import_structure(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd)
{
	struct pvg_rt_command b = *cmd;
	struct wm_rt_plan plan;
	struct pvg_rt_sizes sizes;
	uint64_t host[3];
	if (b.src == b.dst || !wm_rt_range(b.src, 72, 256) ||
	    !wm_rt_decode_blob(b.src_buffer, b.src, &b.inputs))
		return false;
	bool ok = wm_rt_query(&b.inputs, &plan, host) && wm_rt_sizes(&plan, host, &sizes) &&
		  (!sizes.build || wm_rt_alloc_scratch(e->cb, sizes.build, &b.scratch)) && build(e, &b, NULL);
	free((void *)b.inputs.geometries);
	return ok;
}

static bool postbuild(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd)
{
	struct wm_rt_storage *src = wm_rt_lookup(cmd->src_buffer, cmd->src);
	bool current = cmd->operation == PVG_RT_CURRENT_SIZE;
	bool serial = cmd->operation == PVG_RT_SERIAL_SIZE;
	if (!src || !wm_rt_range(cmd->dst, serial ? 16 : 8, 8))
		return false;
	if (serial || cmd->operation == PVG_RT_TOOLS_SIZE) {
		uint64_t params[] = {cmd->dst, wm_rt_export_bytes(src, serial), serial ? 2u : 1u, instances(src)};
		return dispatch(e, RT_SIZE, params, sizeof(params), 1);
	}
	uint64_t query = cmd->dst;
	if (!current) {
		if (!(src->flags & KOSM_AS2_ALLOW_COMPACTION))
			return false;
		struct kosm_s_write_as_size *r = wm_kosm_stream_emit_fixed(e->cb, sizeof(*r));
		if (!r)
			return false;
		uint64_t word = wm_rt_record_size(e->cb, src);
		if (word)
			query = word;
		*r = (struct kosm_s_write_as_size){
			.hdr = KOSM_HDR(KOSM_OP_S_WRITE_AS_SIZE, KOSM_WORDS(*r), 0),
			.id = src->id, .dst = kosm_u64_make(query),
		};
		wm_kosm_emit_barrier(e->cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_AS, KOSM_MTL_STAGE_DISPATCH);
	}
	uint64_t minimum = src->retained;
	uint64_t params[] = {cmd->dst, current && src->size > minimum ? src->size : minimum, current, query};
	return dispatch(e, RT_SIZE, params, sizeof(params), 1);
}

// Consecutive refits in this encoder have no intervening application
// barrier. Group the short, directly readable ones. Others retain the
// general path, including any repack required by their format or stride.
static bool small_refit(const struct pvg_rt_command *c)
{
	if (c->type != PVG_RT_COMMAND || c->operation != PVG_RT_BUILD ||
	    !(c->inputs.flags & PVG_RT_PERFORM_UPDATE) || c->src != c->dst ||
	    c->src_buffer != c->dst_buffer || c->inputs.top || c->inputs.count != 1)
		return false;
	struct kosm_as_geometry g;
	struct wm_rt_plan p;
	return wm_rt_plan(wm_rt_caps(), &c->inputs, &g, false, c->scratch, &p) &&
	       !p.preparation && g.primitives <= (c->inputs.geometries->boxes ? 32u : 10u);
}

static bool refit_batch(struct wm_kosm_enc *e, const struct pvg_rt_command **head)
{
	const struct pvg_rt_command *c = *head;
	uint32_t count = 0;
	for (; c && count < RT_BATCH && small_refit(c); c = c->next.ptr)
		count++;
	if (count < 2)
		return build(e, *head, NULL);
	struct rt_batch batch;
	batch.geometries = wm_kosm_alloc_geometry(e->cb, count * sizeof(*batch.geometries), &batch.ref);
	if (!batch.geometries)
		return false;
	for (uint32_t i = 0; i < count; ++i) {
		if (i)
			*head = (*head)->next.ptr;
		batch.index = i;
		if (!build(e, *head, &batch))
			return false;
	}
	if (!dispatch(e, RT_CAPTURE_BATCH, batch.captures, count * sizeof(*batch.captures), count * 32))
		return false;
	wm_kosm_emit_barrier(e->cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_AS);
	for (uint32_t i = 0; i < count; ++i) {
		struct kosm_s_build_as2 *r = wm_kosm_stream_emit_fixed(e->cb, sizeof(*r));
		if (!r)
			return false;
		*r = batch.builds[i];
	}
	return true;
}

const struct pvg_rt_command *wm_rt_encode(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd)
{
	struct wm_kosm_cb *cb = e->cb;
	bool ok = false;

	// Structures looked up here are used further down, after waits for the
	// Mac that let winemetal's lock go. Only another build or copy could
	// replace them: the program must keep their buffers until this is done.
	AcquireSRWLockExclusive(&rt_encoding);
	wm_kosm_lock();
	if (!wm_rt_caps())
		goto done;
	// AS work has its own stage. The helper expands it to include the
	// dispatch and blit stages it uses for validation and compacted sizes.
	// DXMT's opening fence wait increments sub_ops before any AS work.
	if (e->as_barrier)
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_AS, KOSM_MTL_STAGE_AS);
	else
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES, KOSM_MTL_STAGE_ALL, KOSM_MTL_STAGE_AS);
	switch (cmd->operation) {
	case PVG_RT_BUILD:
		ok = cmd->next.ptr ? refit_batch(e, &cmd) : build(e, cmd, NULL);
		break;
	case PVG_RT_CLONE:
	case PVG_RT_COMPACT:
		ok = copy_structure(e, cmd);
		break;
	case PVG_RT_SERIALIZE:
	case PVG_RT_TOOLS:
		ok = export_structure(e, cmd);
		break;
	case PVG_RT_DESERIALIZE:
		ok = import_structure(e, cmd);
		break;
	case PVG_RT_SERIAL_SIZE:
	case PVG_RT_TOOLS_SIZE:
	case PVG_RT_COMPACTED_SIZE:
	case PVG_RT_CURRENT_SIZE:
		ok = postbuild(e, cmd);
		break;
	}
	if (ok) {
		e->as_barrier = true;
		cb->has_as = true;
		cb->pending_for_dispatch |= KOSM_MTL_STAGE_AS;
		cb->pending_for_blit |= KOSM_MTL_STAGE_AS;
		cb->pending_for_render |= KOSM_MTL_STAGE_AS;
		e->sub_ops++;
		e->has_pipeline = false;
	}
done:
	LeaveCriticalSection(&lock);
	ReleaseSRWLockExclusive(&rt_encoding);
	if (!ok)
		wm_kosm_fail_cb(cb, "invalid or unsupported RT v2 operation");
	return cmd;
}
