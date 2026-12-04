// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: samplers and depth states, libraries, functions,
// pipelines, and events.

#include "wm_internal.h"

// ---------------------------------------------------------------------
// States.

obj_handle_t MTLDevice_newSamplerState(obj_handle_t dev, struct WMTSamplerInfo *info)
{
	static UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_sampler s;
	obj_handle_t h = 0;
	uint32_t number;
	size_t length;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_sampler(info);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	pvg_wire_sampler_init(&s);
	s.min_filter = info->min_filter;
	s.mag_filter = info->mag_filter;
	s.mip_filter = info->mip_filter;
	s.address_s = info->s_address_mode;
	s.address_t = info->t_address_mode;
	s.address_r = info->r_address_mode;
	s.border_colour = info->border_color;
	s.max_anisotropy = info->max_anisotroy ? info->max_anisotroy : 1;
	s.compare = info->compare_function;
	s.normalized = info->normalized_coords;
	s.lod_average = info->lod_average;
	s.argument_buffers = info->support_argument_buffers;
	s.lod_min = info->lod_min_clamp;
	s.lod_max = info->lod_max_clamp;
	{
		// One task object per distinct sampler (wm_statecache.c).
		uint64_t id = 0;

		number = wm_state_shared(K_SAMPLER, &s, sizeof(s), &id);
		if (number) {
			h = new_object(K_SAMPLER);
			if (h) {
				objects[h].u.state.number = number;
				info->gpu_resource_id = id;
			} else if (wm_state_release(number)) {
				wm_destroy_task_object(number);
			}
			LeaveCriticalSection(&lock);
			return h;
		}
	}
	number = wm_take_number();
	length = pvg_wire_sampler(description, sizeof(description), number, &s);
	if (number && length &&
	    create_object(number, RUXNPVG_OBJECT_STATE, NULL, 0, description, (ULONG)length)) {
		uint64_t id = 0;

		// A sampler's resource id is the host's once a command names it.
		if (!wm_place(number, WM_PLACE_SAMPLER, 0, &id))
			pvg_log("FAILED: the placement of sampler %u", number);
		h = new_object(K_SAMPLER);
		if (h) {
			objects[h].u.state.number = number;
			info->gpu_resource_id = id;
			wm_state_made(K_SAMPLER, &s, sizeof(s), number, id);
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: newSamplerState");
	return h;
}

static void stencil(struct pvg_wire_stencil *to, const struct WMTStencilInfo *from)
{
	to->compare = from->stencil_compare_function;
	to->stencil_fail = from->stencil_fail_op;
	to->depth_fail = from->depth_fail_op;
	to->pass = from->depth_stencil_pass_op;
	to->read_mask = from->read_mask;
	to->write_mask = from->write_mask;
}

obj_handle_t MTLDevice_newDepthStencilState(obj_handle_t dev, const struct WMTDepthStencilInfo *info)
{
	static UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_depth_stencil s;
	obj_handle_t h = 0;
	uint32_t number;
	size_t length;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_depth_stencil(info);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	pvg_wire_depth_stencil_init(&s);
	s.compare = info->depth_compare_function;
	s.write = info->depth_write_enabled;
	if (info->front_stencil.enabled) {
		s.has_front = true;
		stencil(&s.front, &info->front_stencil);
	}
	if (info->back_stencil.enabled) {
		s.has_back = true;
		stencil(&s.back, &info->back_stencil);
	}
	// One task object per distinct depth-stencil state (wm_statecache.c).
	number = wm_state_shared(K_DEPTH_STENCIL, &s, sizeof(s), NULL);
	if (number) {
		h = new_object(K_DEPTH_STENCIL);
		if (h)
			objects[h].u.state.number = number;
		else if (wm_state_release(number))
			wm_destroy_task_object(number);
		LeaveCriticalSection(&lock);
		return h;
	}
	number = wm_take_number();
	length = pvg_wire_depth_stencil(description, sizeof(description), number, &s);
	if (number && length &&
	    create_object(number, RUXNPVG_OBJECT_STATE, NULL, 0, description, (ULONG)length)) {
		h = new_object(K_DEPTH_STENCIL);
		if (h) {
			objects[h].u.state.number = number;
			wm_state_made(K_DEPTH_STENCIL, &s, sizeof(s), number, 0);
		}
	}
	LeaveCriticalSection(&lock);
	if (!h)
		pvg_log("FAILED: newDepthStencilState");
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
	EnterCriticalSection(&lock);
	h = new_object(K_DATA);
	if (h) {
		objects[h].u.data.data = copy;
		objects[h].u.data.length = length;
	}
	LeaveCriticalSection(&lock);
	if (!h)
		free(copy);
	return h;
}

static bool has_bytes(const void *hay, size_t hay_len, const char *needle)
{
	size_t nlen = strlen(needle), i;
	const unsigned char *p = hay;

	if (!nlen || hay_len < nlen)
		return false;
	for (i = 0; i <= hay_len - nlen; i++)
		if (p[i] == (unsigned char)needle[0] && memcmp(p + i, needle, nlen) == 0)
			return true;
	return false;
}

static bool is_persistent_compute(const void *data, size_t len)
{
	return has_bytes(data, len, "air.load.device_coherent") &&
	       has_bytes(data, len, "air.wg.barrier") &&
	       !has_bytes(data, len, "threadgroup_position_in_grid") &&
	       !has_bytes(data, len, "thread_position_in_grid");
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
	struct object *d;
	struct memory m;
	obj_handle_t h = 0;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_library(data, err_out);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	d = get(data, K_DATA);
	if (!d) {
		set_error(err_out, "newLibrary: no data");
	} else if (d->u.data.length == 0) {
		// DXMT's helper library (dxmt_command.metal) is left out of
		// this build: an empty one stands for it, and what is made from
		// it is a placeholder that fails if it is ever used.
		h = new_object(K_LIBRARY);
		if (h)
			objects[h].u.library.placeholder = true;
		note_once("DXMT's helper library: placeholders");
	} else if (wm_shader_standin() && !wm_shader_standin_library(d->u.data.data, d->u.data.length)) {
		set_error(err_out, "newLibrary: not one of the triangle's two libraries");
	} else if (allocate(d->u.data.length, WM_USE_LIBRARY, &m)) {
		memcpy(address(&m), d->u.data.data, d->u.data.length);
		h = new_object(K_LIBRARY);
		if (h) {
			objects[h].u.library.memory = m;
			objects[h].u.library.name = wm_passprof_name(d->u.data.data, d->u.data.length);
			objects[h].u.library.persistent_compute =
				is_persistent_compute(d->u.data.data, (size_t)d->u.data.length);
		}
	}
	LeaveCriticalSection(&lock);
	return h;
}

// The last function object the device refused, for a pipeline left
// without it (under winemetal's lock).
static char last_function_refusal[96] = "none";

obj_handle_t MTLLibrary_newFunction(obj_handle_t library, const char *name)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct object *l;
	obj_handle_t h = 0;
	uint32_t number = 0;
	size_t length = 0;
	struct memory lib_mem;
	bool ok = false, persistent = false;

	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_function(library, name);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	l = get(library, K_LIBRARY);
	if (l)
		persistent = l->u.library.persistent_compute;
	if (!l) {
		pvg_log("FAILED: newFunction %s: no library", name);
	} else if (l->u.library.placeholder) {
		// DXMT's helper library: a function of ours where we have one.
		uint32_t helper = wm_helper_function(name);

		h = new_object(K_FUNCTION);
		if (h && helper) {
			objects[h].u.function.number = helper;
		} else if (h) {
			objects[h].u.function.placeholder = true;
			if (name)
				snprintf(objects[h].u.function.placeholder_name,
					 sizeof(objects[h].u.function.placeholder_name), "%s", name);
		}
	} else if (wm_lazy_on()) {
		// Made on the device when a pipeline of it is first used (wm_lazy.c).
		h = wm_lazy_function(library);
		if (h)
			objects[h].u.function.persistent_compute = persistent;
	} else if (l->u.library.function) {
		h = new_object(K_FUNCTION);
		if (h) {
			objects[h].u.function.number = l->u.library.function;
			objects[h].u.function.persistent_compute = persistent;
			wm_fn_handle_added(l->u.library.function);
		}
	} else {
		// A library holds one function; its name is not on the wire.
		number = wm_take_number();
		if (!number)
			snprintf(last_function_refusal, sizeof(last_function_refusal),
				 "no task object number left for it");
		lib_mem = l->u.library.memory;
		length = number ? pvg_wire_function(description, sizeof(description), number, 0,
						    (uint32_t)lib_mem.length)
				: 0;
		if (number && length) {
			// Kept under RUXNUMD_SHADER_DUMP, before the library can go.
			wm_pipelog_library(number, address(&lib_mem), (size_t)lib_mem.length);
			wm_passprof_function(number, l->u.library.name);
			objects[library].references++;
			LeaveCriticalSection(&lock);
			ok = create_object(number, RUXNPVG_OBJECT_FUNCTION, &lib_mem, 0,
					   description + PVG_WIRE_HEAD_FUNCTION,
					   (ULONG)(length - PVG_WIRE_HEAD_FUNCTION));
			EnterCriticalSection(&lock);
			if (--objects[library].references == 0)
				wm_destroy_object(library);
			l = get(library, K_LIBRARY);
			if (ok && l) {
				if (l->u.library.function) {
					wm_destroy_task_object(number);
					h = new_object(K_FUNCTION);
					if (h) {
						objects[h].u.function.number = l->u.library.function;
						objects[h].u.function.persistent_compute = persistent;
						wm_fn_handle_added(l->u.library.function);
					}
				} else {
					l->u.library.function = number;
					wm_fn_made(number, library);
					h = new_object(K_FUNCTION);
					if (h) {
						objects[h].u.function.number = number;
						objects[h].u.function.persistent_compute = persistent;
						wm_fn_handle_added(number);
					}
				}
			} else if (ok) {
				wm_destroy_task_object(number);
			}
			if (!ok)
				snprintf(last_function_refusal, sizeof(last_function_refusal),
					 "object %u, library of %llu bytes, status 0x%08lx", number,
					 (unsigned long long)lib_mem.length, (unsigned long)wm_last_status);
		}
	}
	LeaveCriticalSection(&lock);
	return h;
}

static obj_handle_t placeholder(const char *name)
{
	obj_handle_t h = new_object(K_PLACEHOLDER);

	if (h && name && name[0])
		snprintf(objects[h].u.placeholder_name, sizeof(objects[h].u.placeholder_name), "%s", name);
	return h;
}

obj_handle_t MTLDevice_newComputePipelineState(obj_handle_t dev, const struct WMTComputePipelineInfo *info,
					       obj_handle_t *err_out)
{
	struct object *f;
	obj_handle_t h = 0;

	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	uint32_t number = 0, fn_number = 0;
	size_t length = 0;
	bool ok = false, persistent = false;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_compute_pipeline(info, err_out);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	f = get(info->compute_function, K_FUNCTION);
	if (f)
		persistent = f->u.function.persistent_compute;
	if (f && f->u.function.placeholder) {
		h = placeholder(f->u.function.placeholder_name);
	} else if (f && !f->u.function.number && f->u.function.library) {
		h = wm_lazy_compute(info->compute_function);
		if (h)
			objects[h].u.pipeline.persistent_compute = persistent;
		else
			set_error(err_out, "newComputePipelineState: no handle or guest memory for it");
	} else if (!f || !f->u.function.number) {
		char text[160];

		snprintf(text, sizeof(text), "newComputePipelineState: no function (the last function the device "
			 "refused: %s)", last_function_refusal);
		set_error(err_out, text);
	} else {
		// Operation 11 with the function's number, a state object as the
		// render pipeline is; the threads of a group come with each
		// dispatch's pipeline setting (translate_blit.c).
		fn_number = f->u.function.number;
		number = wm_take_number();
		length = number ? pvg_wire_compute_pipeline(description, sizeof(description), number, fn_number) : 0;
		if (number && length) {
			objects[info->compute_function].references++;
			LeaveCriticalSection(&lock);
			ok = create_object(number, RUXNPVG_OBJECT_STATE, NULL, 0, description, (ULONG)length);
			EnterCriticalSection(&lock);
			if (--objects[info->compute_function].references == 0)
				wm_destroy_object(info->compute_function);
		}
		if (ok) {
			h = new_object(K_COMPUTE_PIPELINE);
			if (h) {
				objects[h].u.pipeline.number = number;
				objects[h].u.pipeline.persistent_compute = persistent;
				objects[h].u.pipeline.functions[0] = fn_number;
				wm_passprof_pipeline(number, fn_number, 0);
				wm_fn_pipeline_made(objects[h].u.pipeline.functions);
			} else {
				wm_destroy_task_object(number);
			}
		} else {
			char text[160];

			snprintf(text, sizeof(text), "newComputePipelineState: the device refused the object (function %u, "
				 "status 0x%08lx; the last function the device refused: %s)", fn_number,
				 (unsigned long)wm_last_status, last_function_refusal);
			set_error(err_out, text);
		}
	}
	LeaveCriticalSection(&lock);
	return h;
}

static bool input_topology_wanted(void)
{
	static int wanted = -1;
	char value[4];

	if (wanted < 0)
		wanted = !(GetEnvironmentVariableA("RUXN_INPUT_TOPOLOGY", value, sizeof(value)) == 1 &&
			   value[0] == '0');
	return wanted != 0;
}

obj_handle_t MTLDevice_newRenderPipelineState(obj_handle_t dev, const struct WMTRenderPipelineInfo *info,
					      obj_handle_t *err_out)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_render_pipeline pipeline;
	struct object *vertex, *fragment;
	obj_handle_t h = 0;
	bool blending = false, ok = false;
	uint32_t number = 0;
	size_t length = 0;
	unsigned i;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_render_pipeline(info, err_out);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	vertex = get(info->vertex_function, K_FUNCTION);
	fragment = info->fragment_function ? get(info->fragment_function, K_FUNCTION) : NULL;
	if (vertex && vertex->u.function.placeholder) {
		h = placeholder(vertex->u.function.placeholder_name);
		goto out;
	}
	{
		// What the wire cannot take, each said with its value.
		char why[160] = "";

		if (!vertex)
			snprintf(why, sizeof(why), "no vertex function (handle %llu; the last function the device "
				 "refused: %s)", (unsigned long long)info->vertex_function, last_function_refusal);
		else if (info->fragment_function && !fragment)
			snprintf(why, sizeof(why), "the fragment function is not one of ours (handle %llu; the last "
				 "function the device refused: %s)", (unsigned long long)info->fragment_function,
				 last_function_refusal);
		else if (fragment && fragment->u.function.placeholder)
			snprintf(why, sizeof(why), "the fragment function is a placeholder (%s)",
				 fragment->u.function.placeholder_name);
		else if (!info->rasterization_enabled)
			snprintf(why, sizeof(why), "rasterization is off (no pipeline without it on the wire)");
		else if (info->raster_sample_count > 1 && info->raster_sample_count != 2 &&
			 info->raster_sample_count != 4 && info->raster_sample_count != 8)
			snprintf(why, sizeof(why), "%u samples (1, 2, 4 or 8)", (unsigned)info->raster_sample_count);
		if (why[0]) {
			wm_pipelog_refused(err_out, why, info, vertex ? vertex->u.function.number : 0,
					   fragment ? fragment->u.function.number : 0, NULL, 0);
			goto out;
		}
	}
	// The wire has no logic operation (Metal's is private API). The D3D11
	// driver reports logic ops so that a blend state with one can be made
	// at all (Unreal's D3D11 renderer makes an XOR one at start-up); a
	// pipeline using it draws as if the operation were COPY. A stand-in.
	if (info->logic_operation_enabled)
		note_once("render pipeline logic operation: drawn as COPY (the wire has none)");
	if (info->alpha_to_coverage_enabled)
		note_once("render pipeline alpha-to-coverage: ignored");
	pvg_wire_render_pipeline_init(&pipeline);
	pipeline.vertex_function = vertex->u.function.number;
	pipeline.fragment_function = fragment ? fragment->u.function.number : 0;
	for (i = 0; i < PVG_WIRE_MOST_COLOURS; i++) {
		const struct WMTColorAttachmentBlendInfo *c = &info->colors[i];

		if (!c->pixel_format)
			continue;
		pipeline.colours[i].format = wm_base_format(c->pixel_format);
		pipeline.colours[i].write_mask = c->write_mask;
		// Blending as the attachment describes it: Metal's factors and
		// operations, which winemetal.h numbers as Metal does.
		if (c->blending_enabled) {
			pipeline.colours[i].blending = true;
			pipeline.colours[i].source_rgb = c->src_rgb_blend_factor;
			pipeline.colours[i].destination_rgb = c->dst_rgb_blend_factor;
			pipeline.colours[i].rgb_operation = c->rgb_blend_operation;
			pipeline.colours[i].source_alpha = c->src_alpha_blend_factor;
			pipeline.colours[i].destination_alpha = c->dst_alpha_blend_factor;
			pipeline.colours[i].alpha_operation = c->alpha_blend_operation;
			blending = true;
		}
	}
	// A pipeline with no target at all is drawn in a pass with no
	// attachment, which gets a throwaway R8 colour target (wm_noattach.c);
	// the pipeline names it with nothing written and no blending, or the
	// device refuses the mismatch. A fragment function writing no colour
	// is fine with that. One writing colour 0 as an integer would not
	// match R8Unorm: the device then refuses the pipeline (its reason in
	// the log), and passes drawing it fail as before.
	for (i = 0; i < PVG_WIRE_MOST_COLOURS && !info->colors[i].pixel_format; i++)
		;
	if (i == PVG_WIRE_MOST_COLOURS && !info->depth_pixel_format && !info->stencil_pixel_format) {
		pipeline.colours[0].format = WMTPixelFormatR8Unorm;
		pipeline.colours[0].write_mask = 0;
	}
	// Setting 4 of the descriptor (helper scene msaa-small); 1 is Metal's default.
	if (info->raster_sample_count > 1)
		pipeline.raster_sample_count = info->raster_sample_count;
	// Metal's inputPrimitiveTopology, setting 11: required of a vertex
	// function that writes the render target array or viewport index.
	// RUXN_INPUT_TOPOLOGY=0 leaves it out, as before 0.3.130.
	if (input_topology_wanted())
		pipeline.input_topology = info->input_primitive_topology;
	// Metal's own tessellation (a post-tessellation vertex function): the
	// settings when one differs from Metal's default, as its serializer.
	if (info->tessellation_partition_mode || info->tessellation_factor_step ||
	    info->tessellation_output_winding_order) {
		pipeline.tessellated = true;
		pipeline.partition_mode = info->tessellation_partition_mode;
		pipeline.max_factor = info->max_tessellation_factor ? info->max_tessellation_factor : 64;
		pipeline.factor_step = info->tessellation_factor_step;
		pipeline.output_winding = info->tessellation_output_winding_order;
	}
	pipeline.depth_format = wm_depth_format(info->depth_pixel_format);
	pipeline.stencil_format = wm_stencil_format(info->stencil_pixel_format);
	if (wm_lazy_on()) {
		// Kept guest-side until a command buffer names it (wm_lazy.c).
		pipeline.vertex_function = pipeline.fragment_function = 0;
		h = wm_lazy_render(info, &pipeline, blending, err_out);
		goto out;
	}
	number = wm_take_number();
	length = number ? pvg_wire_render_pipeline(description, sizeof(description), number, &pipeline) : 0;
	if (number && length) {
		objects[info->vertex_function].references++;
		if (fragment)
			objects[info->fragment_function].references++;
		LeaveCriticalSection(&lock);
		ok = create_object(number, RUXNPVG_OBJECT_STATE, NULL, 0, description, (ULONG)length);
		EnterCriticalSection(&lock);
		if (--objects[info->vertex_function].references == 0)
			wm_destroy_object(info->vertex_function);
		if (fragment && --objects[info->fragment_function].references == 0)
			wm_destroy_object(info->fragment_function);
	}
	if (ok) {
		h = new_object(K_RENDER_PIPELINE);
		if (h) {
			objects[h].u.pipeline.number = number;
			objects[h].u.pipeline.blending = blending;
			objects[h].u.pipeline.functions[0] = pipeline.vertex_function;
			objects[h].u.pipeline.functions[1] = pipeline.fragment_function;
			wm_passprof_pipeline(number, pipeline.vertex_function, pipeline.fragment_function);
			wm_fn_pipeline_made(objects[h].u.pipeline.functions);
		} else {
			wm_destroy_task_object(number);
		}
	} else if (!number) {
		wm_pipelog_refused(err_out, "no task object number left (every number of the task is taken)", info, pipeline.vertex_function,
				   pipeline.fragment_function, NULL, 0);
	} else if (!length) {
		wm_pipelog_refused(err_out, "the description did not fit the wire", info, pipeline.vertex_function,
				   pipeline.fragment_function, NULL, 0);
	} else {
		wm_pipelog_refused(err_out, "the device refused the pipeline object", info, pipeline.vertex_function,
				   pipeline.fragment_function, description, length);
	}
out:
	LeaveCriticalSection(&lock);
	return h;
}

// ---------------------------------------------------------------------
// Events. Commit waits for the GPU, so an event's value is set when the
// command buffer that signals it is committed.


struct wait waits[MOST_WAITS];
static unsigned wait_count;

void set_event_value(obj_handle_t event, uint64_t value)
{
	struct object *e = get(event, K_EVENT);
	unsigned i;

	if (!e)
		return;
	if (value > e->u.event.value)
		e->u.event.value = value;
	for (i = 0; i < wait_count;) {
		if (waits[i].event == event && waits[i].value <= e->u.event.value) {
			SetEvent(waits[i].handle);
			waits[i] = waits[--wait_count];
		} else {
			i++;
		}
	}
}

obj_handle_t MTLDevice_newSharedEvent(obj_handle_t dev)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_shared_event();
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	h = new_object(K_EVENT);
	LeaveCriticalSection(&lock);
	return h;
}

uint64_t MTLSharedEvent_signaledValue(obj_handle_t event)
{
	struct object *e;
	uint64_t v;

	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		v = wm_kosm_shared_event_value(event);
		LeaveCriticalSection(&lock);
		return v;
	}
	EnterCriticalSection(&lock);
	e = get(event, K_EVENT);
	v = e ? e->u.event.value : 0;
	LeaveCriticalSection(&lock);
	return v;
}

void MTLSharedEvent_signalValue(obj_handle_t event, uint64_t value)
{
	CALLED();
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		wm_kosm_shared_event_signal(event, value);
		LeaveCriticalSection(&lock);
		return;
	}
	EnterCriticalSection(&lock);
	set_event_value(event, value);
	LeaveCriticalSection(&lock);
}

bool MTLSharedEvent_waitUntilSignaledValue(obj_handle_t event, uint64_t value, uint64_t timeout)
{
	struct object *e;
	ULONGLONG start = GetTickCount64();
	bool ok;

	CALLED();
	if (wm_kosm_on) {
		uint32_t slot = 0;
		uint64_t cur = 0;
		bool valid;

		EnterCriticalSection(&lock);
		valid = wm_kosm_shared_event_lookup(event, &slot, &cur);
		LeaveCriticalSection(&lock);
		if (!valid)
			return false;
		if (cur >= value)
			return true;
		if (timeout == 0)
			return false;
		return wm_kosm_wait_event(slot, value, timeout);
	}
	EnterCriticalSection(&lock);
	for (;;) {
		e = get(event, K_EVENT);
		if (!e) {
			ok = false;
			break;
		}
		if (e->u.event.value >= value) {
			ok = true;
			break;
		}
		if (!wm_own_ring || timeout == 0) {
			ok = false;
			break;
		}
		DWORD wait_ms = INFINITE;
		if (timeout != ~0ULL) {
			ULONGLONG elapsed = GetTickCount64() - start;
			if (elapsed >= timeout) {
				ok = false;
				break;
			}
			ULONGLONG rem = timeout - elapsed;
			wait_ms = rem > 0xffffffffULL ? INFINITE : (DWORD)rem;
		}
		if (!SleepConditionVariableCS(&retire_cv, &lock, wait_ms) &&
		    GetLastError() == ERROR_TIMEOUT) {
			ok = (e = get(event, K_EVENT)) && e->u.event.value >= value;
			break;
		}
	}
	LeaveCriticalSection(&lock);
	return ok;
}

void MTLSharedEvent_setWin32EventAtValue(obj_handle_t event, obj_handle_t listener, void *nt_event_handle,
					 uint64_t at_value)
{
	struct object *e;

	CALLED();
	(void)listener;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		wm_kosm_shared_event_bind_win32(event, nt_event_handle, at_value);
		LeaveCriticalSection(&lock);
		return;
	}
	EnterCriticalSection(&lock);
	e = get(event, K_EVENT);
	if (!e) {
		pvg_log("FAILED: setWin32EventAtValue on no event");
	} else if (e->u.event.value >= at_value) {
		SetEvent(nt_event_handle);
	} else if (wait_count < MOST_WAITS) {
		waits[wait_count].event = event;
		waits[wait_count].handle = nt_event_handle;
		waits[wait_count].value = at_value;
		wait_count++;
	} else {
		pvg_log("FAILED: too many events waited for");
	}
	LeaveCriticalSection(&lock);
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
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = wm_kosm_new_fence();
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	h = new_object(K_FENCE);
	LeaveCriticalSection(&lock);
	return h;
}
