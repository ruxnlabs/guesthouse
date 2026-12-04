// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: queues, command buffers, encoders, and the
// submits that hand their segments to the device.

#include "wm_internal.h"

// ---------------------------------------------------------------------
// Queues, command buffers and encoders.

obj_handle_t MTLDevice_newCommandQueue(obj_handle_t dev, uint64_t maxCommandBufferCount)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	(void)maxCommandBufferCount;
	if (wm_kosm_on)
		return wm_kosm_new_queue();
	EnterCriticalSection(&lock);
	h = new_object(K_QUEUE);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLCommandQueue_commandBuffer(obj_handle_t queue)
{
	struct command_buffer *cb;
	obj_handle_t h = 0;

	CALLED();
	if (wm_kosm_on)
		return wm_kosm_new_command_buffer(queue);
	(void)queue;
	EnterCriticalSection(&lock);
	cb = calloc(1, sizeof(*cb));
	if (cb && command_memory_count)
		cb->memory = command_memory[--command_memory_count];
	if (cb && (cb->memory.chunk || allocate(COMMAND_BYTES, WM_USE_COMMANDS, &cb->memory))) {
		cb->queue = queue;
		pvg_wire_init(&cb->wire, address(&cb->memory), COMMAND_BYTES);
		cb->inline_low = COMMAND_BYTES;
		cb->status = WMTCommandBufferStatusNotEnqueued;
		h = new_object(K_COMMAND_BUFFER);
		if (h) {
			objects[h].u.command_buffer = cb;
			autorelease(h);
		}
	}
	// With no handle for it, its memory goes back to the pool if there is
	// room, and the rest is freed.
	if (cb && !h) {
		if (cb->memory.chunk && command_memory_count < ARRAYSIZE(command_memory))
			command_memory[command_memory_count++] = cb->memory;
		free(cb);
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: commandBuffer");
	return h;
}

static bool lookup(void *context, obj_handle_t handle, struct pvgx_info *info)
{
	struct object *o;

	memset(info, 0, sizeof(*info));
	if (!handle || handle >= object_count)
		return false;
	o = &objects[handle];
	// What the commands name is held until the command buffer is done
	// (run rn54: a dynamic vertex buffer given back while a draw still
	// named it served the next one, and the draw read the next one's
	// vertices).
	// A pipeline no command buffer has used yet is held too: when this one
	// completes, its functions may go (wm_fndelete.c).
	if (context && (o->kind == K_BUFFER || o->kind == K_TEXTURE ||
			((o->kind == K_RENDER_PIPELINE || o->kind == K_COMPUTE_PIPELINE) && !o->u.pipeline.used)))
		wm_hold(context, handle);
	switch (o->kind) {
	case K_BUFFER:
		info->kind = PVGX_BUFFER;
		info->number = o->u.buffer.number;
		info->offset = o->u.buffer.memory.offset;
		info->fresh = o->u.buffer.fresh != 0;
		return true;
	case K_TEXTURE:
		info->kind = PVGX_TEXTURE;
		info->number = o->u.texture.number;
		info->view = o->u.texture.view_number;
		info->listed = o->u.texture.listed;
		info->base = o->u.texture.base;
		info->base_level = o->u.texture.base_level;
		info->base_slice = o->u.texture.base_slice;
		info->levels = o->u.texture.device_levels;
		info->width = o->u.texture.info.width;
		info->height = o->u.texture.info.height;
		info->stencil = o->u.texture.stencil_number;
		return true;
	case K_RENDER_PIPELINE:
	case K_COMPUTE_PIPELINE:
		// Put on the device now if it waited for its first use (wm_lazy.c).
		if (!wm_lazy_make(handle)) {
			info->kind = PVGX_UNMADE;
			return true;
		}
		o = &objects[handle];
		if (o->kind == K_COMPUTE_PIPELINE) {
			info->kind = PVGX_COMPUTE_PIPELINE;
			info->number = o->u.pipeline.number;
			info->persistent_compute = o->u.pipeline.persistent_compute;
			return true;
		}
		info->kind = PVGX_RENDER_PIPELINE;
		info->number = o->u.pipeline.number;
		info->blending = o->u.pipeline.blending;
		return true;
	case K_DEPTH_STENCIL:
		info->kind = PVGX_DEPTH_STENCIL;
		info->number = o->u.state.number;
		return true;
	case K_SAMPLER:
		info->kind = PVGX_SAMPLER;
		info->number = o->u.state.number;
		return true;
	case K_PLACEHOLDER: {
		char line[160];

		// A pipeline of a DXMT helper function we do not carry: its
		// name, once, in the driver's log too (r132's "(7)").
		pvg_log("FAILED: placeholder pipeline '%s' used", o->u.placeholder_name);
		snprintf(line, sizeof(line), "a placeholder pipeline used (DXMT helper '%s', not carried)",
			 o->u.placeholder_name);
		note_once(line);
		info->kind = PVGX_PLACEHOLDER;
	}
		return true;
	default:
		info->kind = PVGX_OTHER;
		return true;
	}
}

// Where in its command buffer an encoder is, for the frame trace's lines.
static void trace_place(struct command_buffer *cb)
{
	struct object *o;
	char where[160];

	if (!wm_tracing() || !cb)
		return;
	o = cb->open_encoder ? get(cb->open_encoder, K_ENCODER) : NULL;
	if (o)
		snprintf(where, sizeof(where), "%s encoder, segment %u of its command buffer, after %u commands written",
			 o->u.encoder->kind == E_RENDER ? "render" : o->u.encoder->kind == E_BLIT ? "blit" : "compute",
			 cb->segments + 1, o->u.encoder->x.commands);
	else
		snprintf(where, sizeof(where), "command buffer with %u segments, no encoder open", cb->segments);
	wm_trace_place(where);
}

static void note(void *context, const char *what)
{
	trace_place(context);
	note_once(what);
	wm_trace_place(NULL);
}


// Bytes a command carries, at the top of the command buffer's memory going
// down, 256 bytes apart as Metal aligns buffer offsets; the writer's room
// ends below them so no segment is written over them. Under the lock.
#define INLINE_ALIGN 256u

static bool inline_bytes(void *context, const void *bytes, uint64_t length, uint32_t *number, uint64_t *offset)
{
	struct command_buffer *cb = context;
	uint64_t low;

	if (!length || length > cb->inline_low)
		return false;
	low = (cb->inline_low - length) & ~(uint64_t)(INLINE_ALIGN - 1);
	if (low < cb->wire.used)
		return false;
	memcpy((UCHAR *)address(&cb->memory) + low, bytes, length);
	cb->inline_low = low;
	cb->wire.size = low;
	*number = cb->memory.chunk->number;
	*offset = cb->memory.offset + low;
	return true;
}

static bool exec_cb(struct command_buffer *cb, bool queue, uint64_t *stamp_out);
static bool ensure_retire_thread(void);

static void clear_fresh_buffers(const struct command_buffer *cb)
{
	unsigned i;

	if (fresh_buffer_count == 0)
		return;
	// Buffers the command buffer reached are no longer fresh.
	for (i = 1; i < object_count && fresh_buffer_count > 0; i++) {
		if (objects[i].kind != K_BUFFER || !objects[i].u.buffer.fresh)
			continue;
		if (pvgx_find(&cb->resources, objects[i].u.buffer.number) != PVGX_NOT_LISTED &&
		    InterlockedExchange(&objects[i].u.buffer.fresh, 0) == 1)
			InterlockedDecrement(&fresh_buffer_count);
	}
}

#define MOST_IN_FLIGHT 64

struct in_flight_cb {
	struct command_buffer *cb;
	obj_handle_t handle;
	uint64_t stamp;
	struct memory flushed_mem;
};

static struct in_flight_cb in_flight[MOST_IN_FLIGHT];
static unsigned in_flight_head, in_flight_count;
static uint64_t last_submitted_stamp;
static HANDLE retire_wake_event, retire_thread_handle;
static DWORD retire_thread_id;

bool wm_in_flight_active(void)
{
	return in_flight_count > 0;
}

uint64_t wm_last_submitted_stamp(void)
{
	return last_submitted_stamp;
}

bool wm_on_retire_thread(void)
{
	return retire_thread_id != 0 && GetCurrentThreadId() == retire_thread_id;
}

static void flush_pending(struct command_buffer *cb)
{
	if (cb->segments) {
		wm_residency_apply(cb);
		if (!cb->failed && wm_own_ring && ensure_retire_thread()) {
			struct memory next_mem = {0};

			if (command_memory_count)
				next_mem = command_memory[--command_memory_count];
			else
				allocate(COMMAND_BYTES, WM_USE_COMMANDS, &next_mem);
			if (next_mem.chunk) {
				uint64_t stamp = 0;

				while (in_flight_count == MOST_IN_FLIGHT || (in_flight_count && wm_passprof_alone()))
					SleepConditionVariableCS(&retire_cv, &lock, INFINITE);
				if (exec_cb(cb, true, &stamp)) {
					unsigned tail = (in_flight_head + in_flight_count) % MOST_IN_FLIGHT;

					last_submitted_stamp = stamp;
					wm_residency_submitted(stamp);
					in_flight[tail].cb = NULL;
					in_flight[tail].handle = 0;
					in_flight[tail].stamp = stamp;
					in_flight[tail].flushed_mem = cb->memory;
					in_flight_count++;
					SetEvent(retire_wake_event);
					clear_fresh_buffers(cb);
					cb->memory = next_mem;
					cb->segments = 0;
					goto reset_wire;
				}
				if (command_memory_count < MOST_POOLED_COMMAND_MEMORY)
					command_memory[command_memory_count++] = next_mem;
				else
					wm_give_back(&next_mem);
				cb->failed = true;
			}
		}
		if (!cb->failed && !submit(cb))
			cb->failed = true;
		clear_fresh_buffers(cb);
		cb->segments = 0;
	}
reset_wire:
	memset(&cb->resources, 0, sizeof(cb->resources));
	memset(&cb->names, 0, sizeof(cb->names));
	cb->needs_global_residency = false;
	pvg_wire_init(&cb->wire, address(&cb->memory), COMMAND_BYTES);
	cb->inline_low = COMMAND_BYTES;
}

static bool close_segment(struct command_buffer *cb, struct encoder *e)
{
	size_t size;

	// A blit or compute encoder with nothing in it is left out, as
	// neither pvgtri nor pvgcube sends an empty one; a render pass is
	// kept, as its clear is its work.
	if (e->kind != E_RENDER && !e->x.commands) {
		cb->wire = e->before;
		// The bytes commands carry stay below the writer's room.
		cb->wire.size = cb->inline_low;
		return true;
	}
	size = pvg_wire_end(&cb->wire);
	if (!size || cb->wire.failed || cb->segments == MOST_SEGMENTS) {
		pvg_log("FAILED: the command buffer's segments did not fit");
		cb->failed = true;
		return false;
	}
	cb->last_pipeline = wm_passprof_pass(e);
	cb->last_kind = e->kind;
	cb->segment_offset[cb->segments] = cb->memory.offset + e->segment;
	cb->segment_size[cb->segments] = size;
	cb->segments++;
	return true;
}

static void init_encoder_segment(struct command_buffer *cb, struct encoder *e, enum encoder_kind kind,
				 struct WMTRenderPassInfo *pass)
{
	e->before = cb->wire;
	e->segment = cb->wire.used;
	e->residency_done = false;
	pvgx_encoder_init(&e->x, &cb->wire, lookup, note, cb, &cb->resources);
	e->x.inline_bytes = inline_bytes;
	e->x.no_attachment_target = wm_no_attachment_target;
	e->x.persistent_max_groups = wm_persistent_max_groups();
	if (kind == E_RENDER)
		pvgx_begin_render(&e->x, pass);
	else if (kind == E_BLIT)
		pvg_wire_begin_blit(&cb->wire);
	else
		pvg_wire_begin_compute(&cb->wire);
}

static obj_handle_t begin_encoder(obj_handle_t command_buffer, enum encoder_kind kind,
				  struct WMTRenderPassInfo *pass)
{
	struct object *c;
	struct command_buffer *cb;
	struct encoder *e;
	obj_handle_t h = 0;

	EnterCriticalSection(&lock);
	c = get(command_buffer, K_COMMAND_BUFFER);
	if (!c)
		goto out;
	cb = c->u.command_buffer;
	if (cb->open_encoder) {
		pvg_log("FAILED: an encoder begun while another is open");
		cb->failed = true;
		goto out;
	}
	e = calloc(1, sizeof(*e));
	if (!e)
		goto out;
	// A submit takes 16 command buffers at most, and so many resources:
	// what the command buffer holds so far goes to the device now, and the
	// rest follows at commit. Each submit is waited for, so the order holds.
	if (wm_submit_is_full(cb, kind))
		flush_pending(cb);
	e->command_buffer = command_buffer;
	e->kind = kind;
	init_encoder_segment(cb, e, kind, pass);
	h = new_object(K_ENCODER);
	if (h) {
		autorelease(h);
		objects[h].u.encoder = e;
		cb->open_encoder = h;
	}
out:
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t MTLCommandBuffer_renderCommandEncoder(obj_handle_t cmdbuf, struct WMTRenderPassInfo *info)
{
	CALLED();
	if (wm_kosm_on)
		return wm_kosm_begin_render(cmdbuf, info);
	return begin_encoder(cmdbuf, E_RENDER, info);
}

obj_handle_t MTLCommandBuffer_blitCommandEncoder(obj_handle_t cmdbuf)
{
	CALLED();
	if (wm_kosm_on)
		return wm_kosm_begin_blit(cmdbuf);
	return begin_encoder(cmdbuf, E_BLIT, NULL);
}

obj_handle_t MTLCommandBuffer_computeCommandEncoder(obj_handle_t cmdbuf, bool concurrent)
{
	CALLED();
	if (wm_kosm_on)
		return wm_kosm_begin_compute(cmdbuf, concurrent);
	(void)concurrent;
	return begin_encoder(cmdbuf, E_COMPUTE, NULL);
}

static struct encoder *encoder_of(obj_handle_t handle)
{
	struct object *o = get(handle, K_ENCODER);

	return o && !o->u.encoder->ended ? o->u.encoder : NULL;
}

void MTLRenderCommandEncoder_encodeCommands(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	struct encoder *e;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_encode_render(encoder, cmd_head);
		return;
	}
	EnterCriticalSection(&lock);
	e = encoder_of(encoder);
	if (e && e->kind == E_RENDER) {
		struct command_buffer *cb = objects[e->command_buffer].u.command_buffer;

		wm_residency_encode_pass(cb, e, cmd_head);
		pvgx_render_commands(&e->x, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

enum {
	BLIT_SPLIT_RESOURCE_HEADROOM = 16,
	BLIT_SPLIT_WIRE_HEADROOM = 512,
};

void MTLBlitCommandEncoder_encodeCommands(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	struct encoder *e;
	struct command_buffer *cb;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_encode_blit(encoder, cmd_head);
		return;
	}
	EnterCriticalSection(&lock);
	e = encoder_of(encoder);
	if (e && e->kind == E_BLIT) {
		cb = objects[e->command_buffer].u.command_buffer;
		for (; cmd_head && !e->x.failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr) {
			// PVG enforces a 256-resource cap per submit, so a single large
			// blit encoder (e.g. Unity's startup upload batch) must be split
			// and flushed before reaching the cap.
			if (cb->resources.count >= PVGX_MOST_RESOURCES - BLIT_SPLIT_RESOURCE_HEADROOM ||
			    cb->wire.used + BLIT_SPLIT_WIRE_HEADROOM > cb->wire.size) {
				if (!close_segment(cb, e))
					break;
				flush_pending(cb);
				init_encoder_segment(cb, e, E_BLIT, NULL);
			}
			pvgx_blit_command(&e->x, cmd_head);
		}
	}
	LeaveCriticalSection(&lock);
}

void wm_commands_cut(struct encoder *e)
{
	struct command_buffer *cb = objects[e->command_buffer].u.command_buffer;

	if (close_segment(cb, e))
		flush_pending(cb);
	while (in_flight_count > 0)
		SleepConditionVariableCS(&retire_cv, &lock, INFINITE);
	init_encoder_segment(cb, e, E_COMPUTE, NULL);
}

void MTLComputeCommandEncoder_encodeCommands(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	struct encoder *e;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_encode_compute(encoder, cmd_head);
		return;
	}
	EnterCriticalSection(&lock);
	e = encoder_of(encoder);
	if (e && e->kind == E_COMPUTE && !wm_capture_compute(e, cmd_head)) {
		struct command_buffer *cb = objects[e->command_buffer].u.command_buffer;

		wm_residency_encode_pass(cb, e, cmd_head);
		pvgx_compute_commands(&e->x, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

void MTLCommandEncoder_endEncoding(obj_handle_t encoder)
{
	struct encoder *e;
	struct command_buffer *cb;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_end_encoding(encoder);
		return;
	}
	EnterCriticalSection(&lock);
	e = encoder_of(encoder);
	if (!e)
		goto out;
	e->ended = true;
	cb = objects[e->command_buffer].u.command_buffer;
	cb->open_encoder = 0;
	if (e->x.failed && e->x.left_out) {
		// Only this encoder's commands are taken back; the command
		// buffer keeps its other segments and is submitted.
		static unsigned left_out;

		left_out++;
		if (left_out <= 16 || !(left_out & (left_out - 1)))
			pvg_log("FAILED: an encoder left out, the rest of its command buffer goes on (%u so far): %s",
				left_out, e->x.why);
		cb->wire = e->before;
		// The bytes commands carry stay below the writer's room.
		cb->wire.size = cb->inline_low;
		goto out;
	}
	if (e->x.failed) {
		const char *kind = e->kind == E_RENDER ? "render" : e->kind == E_BLIT ? "blit" : "compute";

		if (wm_tracing()) {
			char where[96];

			snprintf(where, sizeof(where), "segment %u of its command buffer, after %u commands written",
				 cb->segments + 1, e->x.commands);
			wm_trace_place(where);
		}
		pvg_log("FAILED: %s encoder: %s; the command buffer will not be submitted", kind, e->x.why);
		wm_note_refused(kind, e->x.why);
		wm_trace_place(NULL);
		if (!cb->why[0])
			snprintf(cb->why, sizeof(cb->why), "%s encoder: %s", kind, e->x.why);
		cb->failed = true;
		cb->wire = e->before;
		// The bytes commands carry stay below the writer's room.
		cb->wire.size = cb->inline_low;
		goto out;
	}
	close_segment(cb, e);
out:
	LeaveCriticalSection(&lock);
}

void MTLCommandEncoder_setLabel(obj_handle_t encoder, obj_handle_t label)
{
	CALLED();
	(void)encoder;
	(void)label;
}

void MTLCommandBuffer_encodeSignalEvent(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value)
{
	struct object *c;
	struct command_buffer *cb;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_cb_signal_event(cmdbuf, event, value);
		return;
	}
	EnterCriticalSection(&lock);
	c = get(cmdbuf, K_COMMAND_BUFFER);
	if (c) {
		cb = c->u.command_buffer;
		if (cb->signals < MOST_SIGNALS) {
			cb->signal_event[cb->signals] = event;
			cb->signal_value[cb->signals] = value;
			cb->signals++;
		} else {
			pvg_log("FAILED: too many events signalled by one command buffer");
		}
	}
	LeaveCriticalSection(&lock);
}

void MTLCommandBuffer_encodeWaitForEvent(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value)
{
	CALLED();
	if (wm_kosm_on) {
		wm_kosm_cb_wait_event(cmdbuf, event, value);
		return;
	}
	(void)cmdbuf;
	if (MTLSharedEvent_signaledValue(event) < value)
		pvg_log("a command buffer waits for an event value not reached (%llu); work is done in "
			"commit order", value);
}

// RUXN_KEEP_SUBMIT=N: the Nth submit is kept on disk (wm_refused.c).
static unsigned keep_submit_number(void)
{
	char value[16];
	DWORD n = GetEnvironmentVariableA("RUXN_KEEP_SUBMIT", value, sizeof(value));

	return n && n < sizeof(value) ? (unsigned)strtoul(value, NULL, 10) : 0;
}

static bool exec_cb(struct command_buffer *cb, bool queue, uint64_t *stamp_out)
{
	static unsigned keep_submit;
	static bool keep_read;
	static UCHAR in[sizeof(struct ruxnpvg_queue) + PVGX_MOST_RESOURCES * sizeof(struct ruxnpvg_resource) +
			MOST_SEGMENTS * sizeof(struct ruxnpvg_command_buffer)];
	size_t hdr_size = queue ? sizeof(struct ruxnpvg_queue) : sizeof(struct ruxnpvg_submit);
	struct ruxnpvg_resource *r = (void *)(in + hdr_size);
	struct ruxnpvg_command_buffer *b;
	unsigned i;

	if (cb->resources.overflow || (max_resources && cb->resources.count > max_resources) ||
	    (max_buffers && cb->segments > max_buffers)) {
		pvg_log("FAILED: a submit of %u resources and %u command buffers is too big", cb->resources.count,
			cb->segments);
		snprintf(cb->why, sizeof(cb->why), "too big for one submit: %u resources and %u segments",
			 cb->resources.count, cb->segments);
		return false;
	}
	// A guard of our own: a command buffer naming an object the device
	// refused to make is refused by it in turn, so it is not sent.
	{
		uint32_t bad = wm_broken_named(cb->resources.ids, cb->resources.count);

		static unsigned held_back;

		if (bad) {
			// The first sixteen, then every 256th, so a log stays readable.
			if (++held_back <= 16 || !(held_back % 256))
				pvg_log("FAILED: a command buffer names object %u, which the device never made: "
					"not sent (%u so far)", bad, held_back);
			snprintf(cb->why, sizeof(cb->why), "it names object %u, which the device never made (%u "
				 "command buffers held back so far)", bad, held_back);
			return false;
		}
	}
	if (!keep_read) {
		keep_submit = keep_submit_number();
		keep_read = true;
	}
	b = (void *)(r + cb->resources.count);
	for (i = 0; i < cb->resources.count; i++) {
		r[i].id = cb->resources.ids[i];
		r[i].flags = cb->resources.flags[i];
	}
	for (i = 0; i < cb->segments; i++) {
		b[i].handle = cb->memory.chunk->handle;
		b[i].pad = 0;
		b[i].offset = cb->segment_offset[i];
		b[i].size = cb->segment_size[i];
	}
	if (queue) {
		struct ruxnpvg_queue *q = (void *)in;

		q->resource_count = cb->resources.count;
		q->buffer_count = cb->segments;
		q->flags = 0;
		q->pad = 0;
	} else {
		struct ruxnpvg_submit *s = (void *)in;

		s->resource_count = cb->resources.count;
		s->buffer_count = cb->segments;
		s->flags = 0;
		s->pad = 0;
	}
	if (wm_log_in_kernel())
		wm_say_before_sending(cb);
	wm_say_live_now_and_then();
	{
		struct ruxnpvg_queue_out qout = { 0 };
		DWORD ioctl = queue ? RUXNPVG_IOCTL_QUEUE : RUXNPVG_IOCTL_SUBMIT;
		const char *op = queue ? "queue" : "submit";
		static unsigned submits;
		const UCHAR *segments[MOST_SEGMENTS];
		uint32_t sizes[MOST_SEGMENTS];
		bool sent;

		for (i = 0; i < cb->segments; i++) {
			segments[i] = cb->memory.chunk->user + cb->segment_offset[i];
			sizes[i] = (uint32_t)cb->segment_size[i];
		}
		wm_inflight_cb(submits + 1, op, cb->resources.ids, cb->resources.flags, cb->resources.count,
			       segments, sizes, cb->segments);
		sent = wm_control(op, ioctl, in, (DWORD)((UCHAR *)(b + cb->segments) - in),
				  queue ? &qout : NULL, queue ? sizeof(qout) : 0);

		if (stamp_out)
			*stamp_out = qout.stamp;
		if (sent && queue)
			wm_passprof_queued(qout.stamp, cb->segments == 1 ? cb->last_pipeline : 0);
		if (sent && queue)
			wm_stuck_keep(qout.stamp, cb->resources.ids, cb->resources.flags, cb->resources.count,
				      segments, sizes, cb->segments);
		submits++;
		if (sent)
			wm_recent_keep(cb->resources.ids, cb->resources.flags, cb->resources.count, segments, sizes,
				       cb->segments);
		if (sent && submits != keep_submit)
			return true;
		if (!sent)
			wm_say_listed_non_resources(cb);
		if (!sent && !cb->why[0])
			snprintf(cb->why, sizeof(cb->why), "the device refused the %s of %u segments and %u resources "
				 "(status 0x%08lx; the first refused ones are kept as C:\\ruxnlog\\refused-PID-N.bin when that folder exists)",
				 op, cb->segments, cb->resources.count, (unsigned long)wm_last_status);
		wm_refused_dump(sent ? op : "refused", cb->resources.ids, cb->resources.flags,
				cb->resources.count, segments, sizes, cb->segments);
		return sent;
	}
}

bool submit(struct command_buffer *cb)
{
	wm_drain_in_flight();
	return exec_cb(cb, false, NULL);
}

static DWORD WINAPI retire_thread_proc(PVOID param)
{
	(void)param;
	for (;;) {
		struct in_flight_cb item;
		struct ruxnpvg_wait wait_arg;
		LONG wait_status = 0;
		bool ok;
		unsigned i;

		EnterCriticalSection(&lock);
		while (in_flight_count == 0) {
			if (wm_process_ending()) {
				LeaveCriticalSection(&lock);
				return 0;
			}
			LeaveCriticalSection(&lock);
			WaitForSingleObject(retire_wake_event, 200);
			EnterCriticalSection(&lock);
		}
		item = in_flight[in_flight_head];
		LeaveCriticalSection(&lock);

		wait_arg.stamp = item.stamp;
		wait_arg.timeout_ns = 10000000000ULL;
		// A submit not finished in ten seconds is not finished: its
		// command memory is still the device's to read, so it is
		// waited for again and not given back (before 0.3.172.0 a
		// timeout ended the wait and the memory went to the next
		// submit). The capture is written with no lock: the thread
		// that holds it may be waiting for room on the ring.
		for (;;) {
			ok = pvg_kmt_control(RUXNPVG_IOCTL_WAIT, &wait_arg, sizeof(wait_arg), NULL, 0, &wait_status);
			if (ok || (ULONG)wait_status != 0xC00000B5u /* STATUS_IO_TIMEOUT */ || wm_process_ending())
				break;
			wm_stuck_write(item.stamp, (unsigned long)wait_status, last_submitted_stamp, in_flight_count);
		}

		EnterCriticalSection(&lock);
		in_flight_head = (in_flight_head + 1) % MOST_IN_FLIGHT;
		in_flight_count--;

		if (item.cb) {
			item.cb->in_flight = false;
			if (ok) {
				item.cb->status = WMTCommandBufferStatusCompleted;
			} else {
				item.cb->status = WMTCommandBufferStatusError;
				if (!item.cb->why[0])
					snprintf(item.cb->why, sizeof(item.cb->why), "the device did not finish it (waiting "
						 "for stamp %llu: status 0x%08lx)", (unsigned long long)item.stamp,
						 (unsigned long)wait_status);
				if (!wm_process_ending())
					pvg_log("FAILED: async wait stamp %llu status 0x%08lx",
						(unsigned long long)item.stamp, (unsigned long)wait_status);
			}
			clear_fresh_buffers(item.cb);
			give_back_command_memory(item.cb);
			wm_let_go(item.cb);
			for (i = 0; i < item.cb->signals; i++)
				set_event_value(item.cb->signal_event[i], item.cb->signal_value[i]);
			if (item.handle < object_count && objects[item.handle].kind == K_COMMAND_BUFFER &&
			    --objects[item.handle].references == 0)
				wm_destroy_object(item.handle);
		} else if (item.flushed_mem.chunk) {
			if (command_memory_count < MOST_POOLED_COMMAND_MEMORY)
				command_memory[command_memory_count++] = item.flushed_mem;
			else
				wm_give_back(&item.flushed_mem);
		}
		wm_retire_deferred(item.stamp);
		wm_residency_retired(item.stamp);
		wm_passprof_retired(item.stamp);
		WakeAllConditionVariable(&retire_cv);
		LeaveCriticalSection(&lock);
	}
}

static bool ensure_retire_thread(void)
{
	if (retire_thread_handle)
		return true;
	if (!retire_wake_event) {
		retire_wake_event = CreateEventW(NULL, FALSE, FALSE, NULL);
		if (!retire_wake_event)
			return false;
	}
	retire_thread_handle = CreateThread(NULL, 0, retire_thread_proc, NULL, 0, &retire_thread_id);
	return retire_thread_handle != NULL;
}

void wm_drain_in_flight(void)
{
	if (GetCurrentThreadId() == retire_thread_id)
		return;
	while (in_flight_count > 0)
		SleepConditionVariableCS(&retire_cv, &lock, INFINITE);
	wm_retire_deferred(UINT64_MAX);
}

ULONG64 committed;
static bool quiet_submits;

void MTLCommandBuffer_commit(obj_handle_t cmdbuf)
{
	struct object *c;
	struct command_buffer *cb;
	unsigned i;
	uint64_t stamp = 0;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_cb_commit(cmdbuf);
		return;
	}
	EnterCriticalSection(&lock);
	c = get(cmdbuf, K_COMMAND_BUFFER);
	if (!c)
		goto out;
	cb = c->u.command_buffer;
	cb->committed = true;
	if (cb->open_encoder) {
		pvg_log("FAILED: commit with an encoder open");
		cb->failed = true;
	}
	if (cb->failed) {
		pvg_log("NOT SUBMITTED: a command buffer of %u segments (see the failure above)", cb->segments);
		cb->status = WMTCommandBufferStatusError;
		goto done_sync;
	}
	if (!cb->segments) {
		if (wm_own_ring && in_flight_count > 0) {
			unsigned last = (in_flight_head + in_flight_count - 1) % MOST_IN_FLIGHT;
			struct command_buffer *lcb = in_flight[last].cb;

			if (cb->signals && lcb && lcb->signals + cb->signals <= MOST_SIGNALS) {
				for (i = 0; i < cb->signals; i++) {
					lcb->signal_event[lcb->signals] = cb->signal_event[i];
					lcb->signal_value[lcb->signals] = cb->signal_value[i];
					lcb->signals++;
				}
				cb->signals = 0;
			} else {
				wm_drain_in_flight();
			}
		}
		cb->status = WMTCommandBufferStatusCompleted;
		goto done_sync;
	}
	wm_residency_apply(cb);
	if (wm_own_ring && ensure_retire_thread()) {
		while (in_flight_count == MOST_IN_FLIGHT || (in_flight_count && wm_passprof_alone()))
			SleepConditionVariableCS(&retire_cv, &lock, INFINITE);
		if (exec_cb(cb, true, &stamp)) {
			unsigned tail = (in_flight_head + in_flight_count) % MOST_IN_FLIGHT;

			if (!quiet_submits)
				pvg_log("queued: %u segments, %u resources (stamp %llu)", cb->segments,
					cb->resources.count, (unsigned long long)stamp);
			last_submitted_stamp = stamp;
			wm_residency_submitted(stamp);
			cb->status = WMTCommandBufferStatusCommitted;
			cb->stamp = stamp;
			cb->in_flight = true;
			in_flight[tail].cb = cb;
			in_flight[tail].handle = cmdbuf;
			in_flight[tail].stamp = stamp;
			in_flight[tail].flushed_mem.chunk = NULL;
			in_flight_count++;
			objects[cmdbuf].references++;
			SetEvent(retire_wake_event);
			if (++committed == 64 && !quiet_submits) {
				pvg_log("64 command buffers: submits are not logged one by one from here on");
				quiet_submits = true;
			}
			goto out;
		}
		cb->status = WMTCommandBufferStatusError;
		goto done_sync;
	}
	if (submit(cb)) {
		if (!quiet_submits)
			pvg_log("submitted: %u segments, %u resources", cb->segments, cb->resources.count);
		cb->status = WMTCommandBufferStatusCompleted;
	} else {
		cb->status = WMTCommandBufferStatusError;
	}
done_sync:
	clear_fresh_buffers(cb);
	give_back_command_memory(cb);
	if (++committed == 64 && !quiet_submits) {
		pvg_log("64 command buffers: submits are not logged one by one from here on");
		quiet_submits = true;
	}
	for (i = 0; i < cb->signals; i++)
		set_event_value(cb->signal_event[i], cb->signal_value[i]);
	wm_let_go(cb);
out:
	LeaveCriticalSection(&lock);
}

void MTLCommandBuffer_waitUntilCompleted(obj_handle_t cmdbuf)
{
	struct object *c;

	CALLED();
	if (wm_kosm_on) {
		wm_kosm_cb_wait(cmdbuf);
		return;
	}
	EnterCriticalSection(&lock);
	for (;;) {
		c = get(cmdbuf, K_COMMAND_BUFFER);
		if (!c || !c->u.command_buffer->in_flight)
			break;
		SleepConditionVariableCS(&retire_cv, &lock, INFINITE);
	}
	LeaveCriticalSection(&lock);
}

enum WMTCommandBufferStatus MTLCommandBuffer_status(obj_handle_t cmdbuf)
{
	struct object *c;
	enum WMTCommandBufferStatus status = WMTCommandBufferStatusError;

	CALLED();
	if (wm_kosm_on)
		return wm_kosm_cb_status(cmdbuf);
	EnterCriticalSection(&lock);
	c = get(cmdbuf, K_COMMAND_BUFFER);
	if (c)
		status = c->u.command_buffer->status;
	LeaveCriticalSection(&lock);
	return status;
}

obj_handle_t MTLCommandBuffer_error(obj_handle_t cmdbuf)
{
	obj_handle_t h = 0;
	struct object *o;
	char text[224];

	CALLED();
	if (wm_kosm_on)
		return wm_kosm_cb_error(cmdbuf);
	if (MTLCommandBuffer_status(cmdbuf) == WMTCommandBufferStatusError) {
		EnterCriticalSection(&lock);
		// The reason, when it was ours (an encoder winemetal could not
		// carry), for DXMT's "Device error:" line.
		o = get(cmdbuf, K_COMMAND_BUFFER);
		if (o && o->u.command_buffer->why[0])
			snprintf(text, sizeof(text), "the command buffer was not submitted: %s",
				 o->u.command_buffer->why);
		else
			snprintf(text, sizeof(text), "the command buffer was not submitted, or the device refused it");
		h = new_string(text);
		if (h)
			objects[h].kind = K_ERROR;
		LeaveCriticalSection(&lock);
	}
	return h;
}

obj_handle_t MTLCommandBuffer_logs(obj_handle_t cmdbuf)
{
	CALLED();
	(void)cmdbuf;
	return 0;
}
