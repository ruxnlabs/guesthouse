// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: what a refused render pipeline was, said in the
// error DXMT logs (which the user-mode driver puts on its FAIL line), and,
// with RUXNUMD_SHADER_DUMP set to a folder, kept on disk so the same
// command can be sent to the device again from the harness on the Mac:
//   air-<fnv>.metallib       every function's library, when it is made
//   pipeline-<fnv>.bin       a refused pipeline's object description (the
//                            wire bytes of the object create)
// The error text names the files by those hashes. Writing happens only
// under the switch and only when objects are made, never in a frame.

#include "wm_internal.h"

#include <stdio.h>

LONG wm_last_status;

// Each function's library, by task object number, as its hash (0: none).
static uint64_t *library_hash_of;
static uint32_t library_hash_room;

static uint64_t fnv1a64(const void *data, size_t length)
{
	const unsigned char *p = data;
	uint64_t h = 0xcbf29ce484222325ull;

	while (length--)
		h = (h ^ *p++) * 0x100000001b3ull;
	return h;
}

static const char *dump_folder(void)
{
	static char folder[MAX_PATH];
	static int read;

	if (!read) {
		DWORD n = GetEnvironmentVariableA("RUXNUMD_SHADER_DUMP", folder, sizeof(folder) - 48);

		if (!n || n >= sizeof(folder) - 48)
			folder[0] = 0;
		read = 1;
	}
	return folder[0] ? folder : NULL;
}

static void write_file(const char *name, const void *data, size_t length)
{
	char path[MAX_PATH + 64];
	HANDLE f;
	DWORD written;

	snprintf(path, sizeof(path), "%s\\%s", dump_folder(), name);
	f = CreateFileA(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return;
	WriteFile(f, data, (DWORD)length, &written, NULL);
	CloseHandle(f);
}

// A function's library as it is made into the task object `number`:
// written once per library under the switch. Under winemetal's lock.
void wm_pipelog_library(uint32_t number, const void *library, size_t length)
{
	uint64_t hash;
	char name[48];

	if (!dump_folder() || !number)
		return;
	hash = fnv1a64(library, length);
	if (number >= library_hash_room) {
		uint32_t room = number + 1024;
		uint64_t *more = realloc(library_hash_of, room * sizeof(*more));

		if (!more)
			return;
		memset(more + library_hash_room, 0, (room - library_hash_room) * sizeof(*more));
		library_hash_of = more;
		library_hash_room = room;
	}
	library_hash_of[number] = hash;
	snprintf(name, sizeof(name), "air-%016llx.metallib", (unsigned long long)hash);
	write_file(name, library, length);
}

static uint64_t library_hash(uint32_t number)
{
	return number < library_hash_room ? library_hash_of[number] : 0;
}

// The render pipeline's settings that reach the wire, appended to `text`.
static void describe(char *text, size_t size, const struct WMTRenderPipelineInfo *info, uint32_t vertex,
		     uint32_t fragment)
{
	size_t n = strlen(text);
	unsigned i;

#define ADD(...) (n += (size_t)snprintf(text + n, n < size ? size - n : 0, __VA_ARGS__), n = n < size ? n : size)
	ADD(" [vertex function %u (air-%016llx), fragment %u (air-%016llx)", vertex,
	    (unsigned long long)library_hash(vertex), fragment, (unsigned long long)library_hash(fragment));
	for (i = 0; i < 8; i++) {
		const struct WMTColorAttachmentBlendInfo *c = &info->colors[i];

		if (!c->pixel_format)
			continue;
		ADD("; colour %u format %u mask %u", i, (unsigned)c->pixel_format, (unsigned)c->write_mask);
		if (c->blending_enabled)
			ADD(" blend %u %u %u / %u %u %u", (unsigned)c->src_rgb_blend_factor,
			    (unsigned)c->dst_rgb_blend_factor, (unsigned)c->rgb_blend_operation,
			    (unsigned)c->src_alpha_blend_factor, (unsigned)c->dst_alpha_blend_factor,
			    (unsigned)c->alpha_blend_operation);
	}
	ADD("; depth format %u stencil format %u; samples %u; rasterization %u; input topology %u",
	    (unsigned)info->depth_pixel_format, (unsigned)info->stencil_pixel_format,
	    (unsigned)info->raster_sample_count, (unsigned)info->rasterization_enabled,
	    (unsigned)info->input_primitive_topology);
	if (info->tessellation_partition_mode || info->tessellation_factor_step ||
	    info->tessellation_output_winding_order)
		ADD("; tessellation partition %u step %u winding %u max %u", (unsigned)info->tessellation_partition_mode,
		    (unsigned)info->tessellation_factor_step, (unsigned)info->tessellation_output_winding_order,
		    (unsigned)info->max_tessellation_factor);
	ADD("; alpha to coverage %u, logic op %u; no vertex descriptor (DXMT fetches vertices in the shader)]",
	    (unsigned)info->alpha_to_coverage_enabled, (unsigned)info->logic_operation_enabled);
#undef ADD
}

// The error text of a refused render pipeline: `why`, the settings, and,
// for a description the device refused, its bytes (kept on disk under the
// switch) and the device's status.
void wm_pipelog_refused(obj_handle_t *err_out, const char *why, const struct WMTRenderPipelineInfo *info,
			uint32_t vertex, uint32_t fragment, const void *description, size_t length)
{
	char text[1536];

	snprintf(text, sizeof(text), "newRenderPipelineState: %s", why);
	if (description && length) {
		uint64_t hash = fnv1a64(description, length);
		size_t n = strlen(text);

		snprintf(text + n, sizeof(text) - n, "; description of %u bytes (pipeline-%016llx.bin), status 0x%08lx",
			 (unsigned)length, (unsigned long long)hash, (unsigned long)wm_last_status);
		if (dump_folder()) {
			char name[48];

			snprintf(name, sizeof(name), "pipeline-%016llx.bin", (unsigned long long)hash);
			write_file(name, description, length);
		}
	}
	describe(text, sizeof(text), info, vertex, fragment);
	{
		size_t n = strlen(text);

		if (n + 2 < sizeof(text)) {
			text[n++] = ' ';
			wm_census(text + n, sizeof(text) - n);
		}
	}
	set_error(err_out, text);
}
