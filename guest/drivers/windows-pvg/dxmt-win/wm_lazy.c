// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: pipelines and their functions put on the device
// when a command buffer first names the pipeline, not when DXMT makes it.
//
// Why: the device makes a pipeline from its entry in the task's object list
// when a command buffer first uses it (harness tess scenes fdelafter,
// fdelzero, 2026-12-01), so a number taken at creation buys nothing until
// then. A game makes thousands of pipelines it never draws with (the
// Wukong benchmark at about frame 240 had 3,121 render and 1,005 compute
// pipelines and 6,405 functions live, r143), and each took one number,
// and each function another, from the task's 32,768.
//
// So at creation everything the guest can check is checked (the
// translator has already run; the description must fit the wire), and the
// description is kept here with the function handles it names. The first
// command buffer that names the pipeline takes the numbers: a function
// object for each function whose library has none on the device now, then
// the pipeline object. From there the function-deletion rule
// (wm_fndelete.c) applies: once a command buffer naming the pipeline has
// completed, its functions go, as no handle of DXMT's keeps a lazy
// function's number (the library's memory makes it again when another
// pipeline needs it). A pipeline released unused never took a number.
//
// What the device refuses at first use cannot be told at creation any
// more: such a pipeline fails the encoder that names it (the command
// buffer is not submitted, with the reason) and is not tried again.
//
// RUXN_LAZY_PIPELINES=0 makes every pipeline and function at creation, as
// 0.3.144 did. Everything here runs under winemetal's lock: DXMT makes
// pipelines on worker threads and encodes on others, and both take it.

#include "wm_internal.h"

struct wm_lazy {
	bool compute;
	bool making;		// a thread is putting it on the device (it may wait for the GPU)
	bool refused;		// the device refused it at first use: not tried again
	bool blending;
	obj_handle_t functions[2];	// K_FUNCTION handles held (vertex, fragment; compute: [0])
	struct pvg_wire_render_pipeline render;	// with the function numbers left 0
	struct WMTRenderPipelineInfo info;	// for the refusal's description
};

static LONG waiting;	// pipelines made and not yet on the device

bool wm_lazy_on(void)
{
	static int on = -1;
	char value[4];

	if (on < 0)
		on = !(GetEnvironmentVariableA("RUXN_LAZY_PIPELINES", value, sizeof(value)) == 1 && value[0] == '0');
	return on != 0;
}

unsigned wm_lazy_waiting(void)
{
	return (unsigned)waiting;
}

// A K_FUNCTION handle for a library's one function, with no number yet.
obj_handle_t wm_lazy_function(obj_handle_t library)
{
	obj_handle_t h = new_object(K_FUNCTION);

	if (h) {
		objects[h].u.function.library = library;
		objects[library].references++;
	}
	return h;
}

// The number of a function on the device, made from its library's memory
// if it has none now; 0 when it cannot be had (*refused: the device said no).
static uint32_t function_number(obj_handle_t handle, bool *refused)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct object *f = get(handle, K_FUNCTION), *l;
	struct memory lib_mem;
	uint32_t number;
	size_t length;

	if (!f)
		return 0;
	if (f->u.function.number)
		return f->u.function.number;	// a helper function, made once by name
	l = get(f->u.function.library, K_LIBRARY);
	if (!l)
		return 0;
	if (l->u.library.function)
		return l->u.library.function;
	number = wm_take_number();
	if (!number)
		return 0;
	// wm_take_number may wait for the GPU with the lock let go; the library
	// is held by the function handle, which the pipeline holds. Another
	// pipeline of the same library may have made its function meanwhile.
	l = &objects[f->u.function.library];
	if (l->u.library.function) {
		if (free_number_count < TASK_NUMBERS_KEPT)
			free_numbers[free_number_count++] = number;
		return l->u.library.function;
	}
	lib_mem = l->u.library.memory;
	length = pvg_wire_function(description, sizeof(description), number, 0, (uint32_t)lib_mem.length);
	if (!length)
		return 0;
	wm_pipelog_library(number, address(&lib_mem), (size_t)lib_mem.length);
	wm_passprof_function(number, l->u.library.name);
	if (!create_object(number, RUXNPVG_OBJECT_FUNCTION, &lib_mem, 0, description + PVG_WIRE_HEAD_FUNCTION,
			   (ULONG)(length - PVG_WIRE_HEAD_FUNCTION))) {
		*refused = true;
		pvg_log("FAILED: function object %u (library of %llu bytes) refused at its pipeline's first use, "
			"status 0x%08lx", number, (unsigned long long)lib_mem.length, (unsigned long)wm_last_status);
		return 0;
	}
	l->u.library.function = number;
	wm_fn_made(number, f->u.function.library);
	return number;
}

static obj_handle_t keep(struct wm_lazy *z, enum kind kind)
{
	obj_handle_t h = new_object(kind);
	unsigned i;

	if (!h) {
		free(z);
		return 0;
	}
	for (i = 0; i < 2; i++)
		if (z->functions[i])
			objects[z->functions[i]].references++;
	objects[h].u.pipeline.lazy = z;
	objects[h].u.pipeline.blending = z->blending;
	waiting++;
	note_first("pipelines put on the device at first use (RUXN_LAZY_PIPELINES=0 for at creation)");
	return h;
}

// A render pipeline kept guest-side. `pipeline` is complete but for its
// function numbers; its fit on the wire is checked with stand-in numbers.
obj_handle_t wm_lazy_render(const struct WMTRenderPipelineInfo *info, const struct pvg_wire_render_pipeline *pipeline,
			    bool blending, obj_handle_t *err_out)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct pvg_wire_render_pipeline probe = *pipeline;
	struct wm_lazy *z;

	probe.vertex_function = TASK_NUMBERS_KEPT - 1;
	probe.fragment_function = info->fragment_function ? TASK_NUMBERS_KEPT - 1 : 0;
	if (!pvg_wire_render_pipeline(description, sizeof(description), TASK_NUMBERS_KEPT - 1, &probe)) {
		wm_pipelog_refused(err_out, "the description did not fit the wire", info, 0, 0, NULL, 0);
		return 0;
	}
	z = calloc(1, sizeof(*z));
	if (!z) {
		wm_pipelog_refused(err_out, "no guest memory for the pipeline's description", info, 0, 0, NULL, 0);
		return 0;
	}
	z->render = *pipeline;
	z->info = *info;
	z->blending = blending;
	z->functions[0] = info->vertex_function;
	z->functions[1] = info->fragment_function;
	return keep(z, K_RENDER_PIPELINE);
}

obj_handle_t wm_lazy_compute(obj_handle_t function)
{
	struct wm_lazy *z = calloc(1, sizeof(*z));

	if (!z)
		return 0;
	z->compute = true;
	z->functions[0] = function;
	return keep(z, K_COMPUTE_PIPELINE);
}

// Its record goes: the function handles it held are let go.
static void drop(struct object *o)
{
	struct wm_lazy *z = o->u.pipeline.lazy;
	unsigned i;

	o->u.pipeline.lazy = NULL;
	waiting--;
	for (i = 0; i < 2; i++)
		if (z->functions[i])
			wm_release(z->functions[i]);
	free(z);
}

void wm_lazy_destroyed(struct object *o)
{
	if (o->u.pipeline.lazy)
		drop(o);
}

// Puts the pipeline `h` on the device if it is not there yet: false when it
// cannot be (the encoder naming it then fails).
bool wm_lazy_make(obj_handle_t h)
{
	UCHAR description[PVG_WIRE_MOST_DESCRIPTION];
	struct object *o;
	struct wm_lazy *z;
	uint32_t functions[2] = { 0, 0 }, number;
	bool refused = false, ok;
	size_t length;
	unsigned i;

	// Taking a number may wait for the GPU with the lock let go, so another
	// thread encoding the same pipeline waits for the first to finish.
	for (;;) {
		o = &objects[h];
		z = o->u.pipeline.lazy;
		if (o->u.pipeline.number)
			return true;
		if (!z || z->refused)
			return false;
		if (!z->making)
			break;
		SleepConditionVariableCS(&retire_cv, &lock, 1);
	}
	z->making = true;
	for (i = 0; i < 2; i++) {
		uint32_t one[2] = { 0, 0 };

		if (!z->functions[i])
			continue;
		one[0] = function_number(z->functions[i], &refused);
		if (!one[0])
			goto failed;
		// Counted for this pipeline at once, so that it cannot be deleted
		// while the next number is waited for (wm_fndelete.c).
		functions[i] = one[0];
		wm_fn_pipeline_made(one);
	}
	number = wm_take_number();
	o = &objects[h];
	if (!number)
		goto failed;
	if (z->compute) {
		length = pvg_wire_compute_pipeline(description, sizeof(description), number, functions[0]);
	} else {
		z->render.vertex_function = functions[0];
		z->render.fragment_function = functions[1];
		length = pvg_wire_render_pipeline(description, sizeof(description), number, &z->render);
	}
	ok = length && create_object(number, RUXNPVG_OBJECT_STATE, NULL, 0, description, (ULONG)length);
	if (!ok) {
		refused = true;
		if (z->compute)
			pvg_log("FAILED: compute pipeline %u (function %u) refused at first use, status 0x%08lx", number,
				functions[0], (unsigned long)wm_last_status);
		else
			wm_pipelog_refused(NULL, "the device refused the pipeline object at its first use", &z->info,
					   functions[0], functions[1], description, length);
		goto failed;
	}
	o->u.pipeline.number = number;
	o->u.pipeline.functions[0] = functions[0];
	o->u.pipeline.functions[1] = functions[1];
	wm_passprof_pipeline(number, functions[0], functions[1]);
	// The functions' numbers now wait for this pipeline's first completed
	// command buffer (wm_fndelete.c), not for handles: let them go.
	drop(o);
	return true;
failed:
	wm_fn_pipeline_done(functions);
	z->making = false;
	if (refused) {
		z->refused = true;
		wm_note_refused(z->compute ? "compute pipeline at first use" : "render pipeline at first use",
				"the device refused it (see the FAILED line)");
	}
	return false;
}
