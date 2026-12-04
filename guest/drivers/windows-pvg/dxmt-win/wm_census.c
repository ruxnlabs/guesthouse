// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: the task's objects counted by kind. Every object
// the device holds for this process (library functions, pipelines, states,
// textures, views, buffer objects) takes one of the task's numbers, of
// which the driver has TASK_MAX_OBJECTS (32768, ruxnwddm/pvg.h); a number
// is taken when an object is made and comes back when it is deleted.
// Functions go once their pipelines have been used (wm_fndelete.c), and
// pipelines take their numbers at first use (wm_lazy.c). The census is said with every refused pipeline and, through
// RuxnObjectCensus, in the user-mode driver's frame statistics.

#include "wm_internal.h"

#include <stdio.h>

enum census_kind {
	C_BUFFER, C_TEXTURE, C_VIEW, C_SURFACE, C_FUNCTION, C_RENDER_PIPELINE, C_COMPUTE_PIPELINE,
	C_DEPTH_STENCIL, C_SAMPLER, C_OTHER, C_KINDS
};

static const char *const census_names[C_KINDS] = {
	"buffer objects", "textures", "views", "surface textures", "functions", "render pipelines",
	"compute pipelines", "depth-stencil states", "samplers", "other",
};

// The kind of each live number, 1 + census_kind (0: none).
static unsigned char kind_of[TASK_NUMBERS_KEPT];
static volatile LONG live[C_KINDS], live_total, most_total;

// The operation a state object's description begins with (pvg_wire.h's
// sampler 3, depth-stencil 4, compute pipeline 11, render pipeline 14).
static enum census_kind state_kind(const void *tail, ULONG size)
{
	uint32_t op = 0;

	if (size >= 4)
		memcpy(&op, tail, 4);
	switch (op) {
	case 3: return C_SAMPLER;
	case 4: return C_DEPTH_STENCIL;
	case 11: return C_COMPUTE_PIPELINE;
	case 14: return C_RENDER_PIPELINE;
	default: return C_OTHER;
	}
}

void wm_census_made(uint32_t number, ULONG kind, const void *tail, ULONG tail_size)
{
	enum census_kind k;
	LONG total, most;

	switch (kind) {
	case RUXNPVG_OBJECT_BUFFER: k = C_BUFFER; break;
	case RUXNPVG_OBJECT_TEXTURE: k = C_TEXTURE; break;
	case RUXNPVG_OBJECT_TEXTURE_VIEW: k = C_VIEW; break;
	case RUXNPVG_OBJECT_SURFACE_TEXTURE: k = C_SURFACE; break;
	case RUXNPVG_OBJECT_FUNCTION: k = C_FUNCTION; break;
	case RUXNPVG_OBJECT_STATE: k = state_kind(tail, tail_size); break;
	default: k = C_OTHER; break;
	}
	if (number >= TASK_NUMBERS_KEPT || kind_of[number])
		return;
	kind_of[number] = (unsigned char)(k + 1);
	InterlockedIncrement(&live[k]);
	total = InterlockedIncrement(&live_total);
	while ((most = most_total) < total && InterlockedCompareExchange(&most_total, total, most) != most)
		;
}

void wm_census_deleted(uint32_t number)
{
	if (number >= TASK_NUMBERS_KEPT || !kind_of[number])
		return;
	InterlockedDecrement(&live[kind_of[number] - 1]);
	InterlockedDecrement(&live_total);
	kind_of[number] = 0;
}

// "N live of M (most K): ..." into `out`.
void wm_census(char *out, size_t size)
{
	size_t n;
	unsigned k;

	n = (size_t)snprintf(out, size, "%ld live task objects of %llu (most %ld, numbers taken %u, free %u):",
			     live_total, (unsigned long long)max_objects, most_total, wm_numbers_taken(),
			     free_number_count);
	for (k = 0; k < C_KINDS && n < size; k++)
		if (live[k])
			n += (size_t)snprintf(out + n, size - n, " %s %ld,", census_names[k], live[k]);
	if (n && n < size && out[n - 1] == ',')
		out[n - 1] = 0;
	// Pipelines made but not yet used take no number (wm_lazy.c).
	n = strlen(out);
	if (n < size && wm_lazy_on())
		snprintf(out + n, size - n, "; pipelines waiting for first use %u", wm_lazy_waiting());
}

// What a number a command buffer lists is, when the device would not take
// it as a resource (the driver's build_exec_payload refuses anything but a
// live buffer, texture or surface texture with STATUS_INVALID_PARAMETER):
// NULL for a live resource.
const char *wm_census_not_resource(uint32_t number)
{
	unsigned k;

	if (number >= TASK_NUMBERS_KEPT || !kind_of[number])
		return "not a live object";
	k = kind_of[number] - 1u;
	if (k == C_BUFFER || k == C_TEXTURE || k == C_SURFACE)
		return NULL;
	return census_names[k];
}

// For the user-mode driver's frame statistics (found by name; cdecl so the
// 32-bit name is undecorated). Returns the text's length.
__declspec(dllexport) unsigned RuxnObjectCensus(char *out, unsigned size)
{
	if (!out || !size)
		return 0;
	wm_census(out, size);
	return (unsigned)strlen(out);
}
