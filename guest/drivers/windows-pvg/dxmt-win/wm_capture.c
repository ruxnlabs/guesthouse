// SPDX-License-Identifier: MIT
//
// What one dispatch of a compute shader of a program reads and writes, kept
// as files, so the same dispatch can be run again elsewhere (d3d12cs on our
// adapter, the DXIL reference on the build machine) and the results compared.
//
//   RUXN_CAPTURE_CS=HEX       the shader's name as RUXN_PASS_PROFILE prints it
//                             (the profile has to be on: it keeps the names)
//   RUXN_CAPTURE_DIR=FOLDER   where the files go
//   RUXN_CAPTURE_SKIP=N       dispatches of the shader to let go by first
//   RUXN_CAPTURE_COUNT=N      dispatches to keep (1 unless given)
//   RUXN_CAPTURE_AFTER=R,N    the first N entries of root R are what it writes
//
// A pass has several dispatches, and each reads what the ones before it
// wrote. So the pass is cut in two places: what comes before the dispatch
// goes to the device and is waited for, the memory is kept; the dispatch
// goes alone and is waited for, and what it wrote is kept; the rest of the
// pass follows. The bindings the pass had set are set again after each cut.
//
// Kept for capture N: capN.txt (the dispatch, the root arguments, each
// table's entries), capN-arg0.bin and -arg1.bin (buffers 0 and 1: the root
// arguments), capN-rR.bin (the memory of ours a root argument points at: a
// descriptor table, a constant buffer), capN-ADDRESS.bin (a buffer a
// table's entry names: address and length, 32 bytes an entry) and
// capN-after-ADDRESS.bin (the same once the dispatch has run). An entry
// that is a texture or a typed buffer has no address and is only noted.
//
// Called under winemetal's lock, on the thread that encodes.

#include "wm_internal.h"
#include "translate_internal.h"

#include <stdio.h>

#define MOST_ROOTS	16
#define MOST_ENTRIES	16
#define MOST_KEPT	256
#define SMALL_BYTES	65536
#define MOST_BYTES	(1024ull << 20)

static uint64_t wanted;
static char dir[MAX_PATH];
static unsigned skip, seen, taken, most = 1;
static int after_root = -1, after_entries;

static bool on(void)
{
	static int is = -1;

	if (is < 0) {
		char text[32];
		DWORD n = GetEnvironmentVariableA("RUXN_CAPTURE_CS", text, sizeof(text));

		wanted = n && n < sizeof(text) ? strtoull(text, NULL, 16) : 0;
		n = GetEnvironmentVariableA("RUXN_CAPTURE_DIR", dir, sizeof(dir));
		if (!n || n >= sizeof(dir))
			wanted = 0;
		n = GetEnvironmentVariableA("RUXN_CAPTURE_SKIP", text, sizeof(text));
		skip = n && n < sizeof(text) ? strtoul(text, NULL, 10) : 0;
		n = GetEnvironmentVariableA("RUXN_CAPTURE_COUNT", text, sizeof(text));
		if (n && n < sizeof(text))
			most = strtoul(text, NULL, 10);
		n = GetEnvironmentVariableA("RUXN_CAPTURE_AFTER", text, sizeof(text));
		if (n && n < sizeof(text) && sscanf(text, "%d,%d", &after_root, &after_entries) != 2)
			after_root = -1;
		is = wanted != 0;
	}
	return is;
}

static bool binds_wanted(const struct wmtcmd_base *cmd)
{
	const struct wmtcmd_compute_setpso *c = (const void *)cmd;
	struct object *o = get(c->pso, K_COMPUTE_PIPELINE);

	return o && o->u.pipeline.number && wm_passprof_shader(o->u.pipeline.number) == wanted;
}

static bool dispatches(const struct wmtcmd_base *cmd)
{
	return cmd->type == WMTComputeCommandDispatch || cmd->type == WMTComputeCommandDispatchIndirect ||
	       cmd->type == WMTComputeCommandDispatchThreads;
}

// The dispatch of these commands to keep, if any.
static const struct wmtcmd_base *find(const struct wmtcmd_base *cmd)
{
	bool bound = false;

	for (; cmd; cmd = NEXT(cmd)) {
		if (cmd->type == WMTComputeCommandSetPSO)
			bound = binds_wanted(cmd);
		else if (bound && dispatches(cmd) && seen++ >= skip)
			return cmd;
	}
	return NULL;
}

static void write_file(const char *name, const void *data, ULONG64 bytes)
{
	char path[MAX_PATH + 64];
	FILE *f;

	snprintf(path, sizeof(path), "%s\\%s", dir, name);
	f = fopen(path, "wb");
	if (!f)
		return;
	fwrite(data, 1, (size_t)bytes, f);
	fclose(f);
}

// The memory of a buffer object of DXMT's from an offset on.
static const UCHAR *buffer_at(obj_handle_t buffer, uint64_t offset, ULONG64 *bytes)
{
	struct object *o = get(buffer, K_BUFFER);

	if (!o || !o->u.buffer.memory.chunk || offset >= o->u.buffer.memory.length)
		return NULL;
	*bytes = o->u.buffer.memory.length - offset;
	return o->u.buffer.memory.chunk->user + o->u.buffer.memory.offset + offset;
}

// What the dispatch at `at` is bound to, kept: before it runs, or (after)
// what it wrote.
static void keep(const struct wmtcmd_base *cmd, const struct wmtcmd_base *at, bool after)
{
	static uint64_t kept[MOST_KEPT];
	const UCHAR *arg[2] = { NULL, NULL };
	ULONG64 arg_bytes[2] = { 0, 0 }, bytes;
	char name[MAX_PATH + 64];
	unsigned which, i, j, k, kept_count = 0;
	FILE *notes = NULL;

	for (; cmd != at; cmd = NEXT(cmd)) {
		if (cmd->type == WMTComputeCommandSetBytes) {
			const struct wmtcmd_compute_setbytes *c = (const void *)cmd;

			if (c->index < 2) {
				arg[c->index] = c->bytes.ptr;
				arg_bytes[c->index] = c->length;
			}
		} else if (cmd->type == WMTComputeCommandSetBuffer) {
			const struct wmtcmd_compute_setbuffer *c = (const void *)cmd;

			if (c->index < 2 && (arg[c->index] = buffer_at(c->buffer, c->offset, &bytes)) != NULL)
				arg_bytes[c->index] = bytes < 4096 ? bytes : 4096;
		} else if (cmd->type == WMTComputeCommandSetPSO && !after) {
			const struct wmtcmd_compute_setpso *c = (const void *)cmd;

			if (!notes) {
				snprintf(name, sizeof(name), "%s\\cap%u.txt", dir, taken);
				notes = fopen(name, "w");
				if (!notes)
					return;
				fprintf(notes, "shader %016llx\n", (unsigned long long)wanted);
			}
			if (binds_wanted(cmd))
				fprintf(notes, "threads %llu %llu %llu\n", (unsigned long long)c->threadgroup_size.width,
					(unsigned long long)c->threadgroup_size.height,
					(unsigned long long)c->threadgroup_size.depth);
		}
	}
	if (!after && notes) {
		const struct wmtcmd_compute_dispatch *c = (const void *)at;
		const struct wmtcmd_compute_dispatch_indirect *in = (const void *)at;
		const UCHAR *indirect = at->type == WMTComputeCommandDispatchIndirect
						? buffer_at(in->indirect_args_buffer, in->indirect_args_offset, &bytes) : NULL;
		uint32_t groups[3] = { 0, 0, 0 };

		if (indirect && bytes >= 12)
			memcpy(groups, indirect, 12);
		else if (at->type != WMTComputeCommandDispatchIndirect)
			groups[0] = (uint32_t)c->size.width, groups[1] = (uint32_t)c->size.height, groups[2] = (uint32_t)c->size.depth;
		fprintf(notes, "%s %u %u %u\n", at->type == WMTComputeCommandDispatchThreads ? "dispatch-threads" :
			at->type == WMTComputeCommandDispatchIndirect ? "dispatch-indirect" : "dispatch", groups[0], groups[1], groups[2]);
		for (which = 0; which < 2; which++) {
			if (!arg[which])
				continue;
			snprintf(name, sizeof(name), "cap%u-arg%u.bin", taken, which);
			write_file(name, arg[which], arg_bytes[which]);
		}
	}
	for (i = 0; arg[0] && i < MOST_ROOTS && (i + 1) * 8 <= arg_bytes[0]; i++) {
		uint64_t address, room = 0;
		const UCHAR *table;

		memcpy(&address, arg[0] + i * 8, 8);
		table = wm_memory_at(address, &room);
		if (after && (int)i != after_root)
			continue;
		if (!after)
			fprintf(notes, "root %u: %016llx%s\n", i, (unsigned long long)address, table ? "" : " (not memory of ours)");
		if (!table)
			continue;
		if (!after) {
			snprintf(name, sizeof(name), "cap%u-r%u.bin", taken, i);
			write_file(name, table, room < SMALL_BYTES ? room : SMALL_BYTES);
		}
		for (j = 0; j < (after ? (unsigned)after_entries : MOST_ENTRIES) && (j + 1) * 32 <= room; j++) {
			uint64_t entry[4], entry_room = 0;
			const UCHAR *data;

			memcpy(entry, table + j * 32, 32);
			data = wm_memory_at(entry[0], &entry_room);
			if (!data || !entry[1] || entry[1] > entry_room || entry[1] > MOST_BYTES) {
				if (!after)
					fprintf(notes, "  entry %u: %016llx %016llx %016llx %016llx (no buffer of ours)\n", j,
						(unsigned long long)entry[0], (unsigned long long)entry[1],
						(unsigned long long)entry[2], (unsigned long long)entry[3]);
				continue;
			}
			if (!after)
				fprintf(notes, "  entry %u: %016llx, %llu bytes\n", j, (unsigned long long)entry[0],
					(unsigned long long)entry[1]);
			for (k = 0; k < kept_count && kept[k] != entry[0]; k++)
				;
			if (k < kept_count || kept_count == MOST_KEPT)
				continue;	// the same buffer through another table
			kept[kept_count++] = entry[0];
			snprintf(name, sizeof(name), "cap%u-%s%016llx.bin", taken, after ? "after-" : "", (unsigned long long)entry[0]);
			write_file(name, data, entry[1]);
		}
	}
	if (notes)
		fclose(notes);
}

// The bindings the pass had set before `stop`, set again in a new segment.
static void set_again(struct encoder *e, const struct wmtcmd_base *head, const struct wmtcmd_base *stop)
{
	e->x.state_only = true;
	e->x.stop_at = stop;
	if (head != stop)
		pvgx_compute_commands(&e->x, head);
	e->x.state_only = false;
	e->x.stop_at = NULL;
}

// A compute pass's commands: encoded here, with a dispatch kept, when the
// pass has one that is wanted. False when there is nothing to keep.
bool wm_capture_compute(struct encoder *e, const struct wmtcmd_base *head)
{
	const struct wmtcmd_base *at, *rest;

	if (!on() || taken >= most)
		return false;
	at = find(head);
	if (!at)
		return false;
	rest = NEXT(at);
	e->x.stop_at = at;
	if (head != at)
		pvgx_compute_commands(&e->x, head);
	wm_commands_cut(e);
	keep(head, at, false);
	set_again(e, head, at);
	e->x.stop_at = rest;
	pvgx_compute_commands(&e->x, at);
	wm_commands_cut(e);
	if (after_root >= 0)
		keep(head, at, true);
	set_again(e, head, rest);
	if (rest)
		pvgx_compute_commands(&e->x, rest);
	taken++;
	return true;
}
