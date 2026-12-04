// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: where the device's time goes, by pipeline.
//
// With RUXN_PASS_PROFILE=FILE in the process's environment every submit of
// one pass is timed from the end of the submit before it (or from its own
// queueing, if later) to its own end, and the time is added to the pipeline
// its pass bound last (a blit pass has none). Every 2,000 submits FILE is
// written again: the pipelines that took the most time, each with the hash
// of the DXBC of its shaders (the name RUXNUMD_SHADER_DUMP gives the file),
// so a pass that keeps the GPU busy can be found among thousands. It was
// made for Unreal's Nanite (2026-12-02), whose compute passes held the GPU
// for seconds. Nothing is kept or timed without the switch.

#include "wm_internal.h"

#include <stdio.h>

#define MOST_NUMBERS	32768	// a task's object numbers
#define LIBRARIES	8192
#define FLIGHTS		256
#define SAID		32

static char path[MAX_PATH];
static struct { uint64_t library, dxbc[2]; } libraries[LIBRARIES];
static uint64_t function_library[MOST_NUMBERS];
// What the slowest pass of a pipeline was: its target's size, its commands.
struct pass_shape {
	uint32_t width, height, commands, draws, indirect_draws, most_instances, most_elements;
	uint32_t computes[8], compute_count;	// a compute pass's pipelines, in order
};
static struct pass_shape encoded;	// the pass encoded last

static struct pipeline_time {
	struct pass_shape slowest;
	uint64_t shaders[2];	// the DXBC's names, looked up when the pipeline is made: a function's number is used again
	uint64_t passes, us, most_us;
} pipelines[MOST_NUMBERS];
static struct { uint64_t stamp; uint32_t pipeline; LONGLONG queued; struct pass_shape shape; } flights[FLIGHTS];
static LONGLONG last_end, frequency;
// The passes last finished, in order: which pipeline, how long.
#define TRAIL	2048
static struct { uint32_t pipeline, us; } trail[TRAIL];
static unsigned trail_next;

static bool on(void)
{
	static int is = -1;

	if (is < 0) {
		LARGE_INTEGER f;
		DWORD n = GetEnvironmentVariableA("RUXN_PASS_PROFILE", path, sizeof(path));

		is = n && n < sizeof(path);
		QueryPerformanceFrequency(&f);
		frequency = f.QuadPart ? f.QuadPart : 1;
	}
	return is;
}

// RUXN_PASS_ALONE=1 (with the profile): a submit is queued only when none is
// in flight, so that a pass's time is its own and not the wait for the ones
// before it. Slower; for finding which pass is the heavy one.
bool wm_passprof_alone(void)
{
	static int alone = -1;

	if (alone < 0) {
		char value[4];

		alone = on() && GetEnvironmentVariableA("RUXN_PASS_ALONE", value, sizeof(value)) == 1 && value[0] == '1';
	}
	return alone;
}

static LONGLONG now(void)
{
	LARGE_INTEGER t;

	QueryPerformanceCounter(&t);
	return t.QuadPart;
}

static uint64_t fnv(const void *data, size_t length)
{
	const unsigned char *p = data;
	uint64_t h = 0xcbf29ce484222325ull;

	while (length--)
		h = (h ^ *p++) * 0x100000001b3ull;
	return h;
}

// A library the translator made (or the cache gave), of these shaders.
void wm_passprof_compiled(const void *library, size_t length, uint64_t dxbc1, uint64_t dxbc2)
{
	uint64_t h;
	unsigned slot, tries;

	if (!on() || !library)
		return;
	h = fnv(library, length);
	slot = (unsigned)(h % LIBRARIES);
	for (tries = 0; tries < 64 && libraries[slot].library && libraries[slot].library != h; tries++)
		slot = (slot + 1) % LIBRARIES;
	libraries[slot].library = h;
	libraries[slot].dxbc[0] = dxbc1;
	libraries[slot].dxbc[1] = dxbc2;
}

// A library's name here: the hash of its bytes as the translator gave them
// (the memory a library is kept in is longer). 0 without the switch.
uint64_t wm_passprof_name(const void *library, size_t length)
{
	return on() && library ? fnv(library, length) : 0;
}

// The device's function of this number is made from the library of this name.
void wm_passprof_function(uint32_t number, uint64_t library_name)
{
	if (on() && number < MOST_NUMBERS)
		function_library[number] = library_name;
}

static uint64_t dxbc_of(uint32_t function, unsigned which)
{
	uint64_t h = function < MOST_NUMBERS ? function_library[function] : 0;
	unsigned slot = (unsigned)(h % LIBRARIES), tries;

	for (tries = 0; h && tries < 64 && libraries[slot].library; tries++) {
		if (libraries[slot].library == h)
			return libraries[slot].dxbc[which];
		slot = (slot + 1) % LIBRARIES;
	}
	return 0;
}

void wm_passprof_pipeline(uint32_t number, uint32_t function0, uint32_t function1)
{
	if (!on() || number >= MOST_NUMBERS)
		return;
	memset(&pipelines[number], 0, sizeof(pipelines[number]));
	pipelines[number].shaders[0] = dxbc_of(function0, 0);
	pipelines[number].shaders[1] = function1 ? dxbc_of(function1, 0) : dxbc_of(function0, 1);
}

// The DXBC's name of a pipeline's first shader (wm_capture.c); 0 with the profile off.
uint64_t wm_passprof_shader(uint32_t number)
{
	return on() && number < MOST_NUMBERS ? pipelines[number].shaders[0] : 0;
}

// A pass has been encoded: its pipeline (bound last), and its shape for the
// submit that takes it. Under winemetal's lock.
uint32_t wm_passprof_pass(const struct encoder *e)
{
	encoded.width = e->kind == E_RENDER ? e->x.width : 0;
	encoded.height = e->kind == E_RENDER ? e->x.height : 0;
	encoded.commands = e->x.commands;
	encoded.draws = e->x.draws;
	encoded.indirect_draws = e->x.indirect_draws;
	encoded.most_instances = e->x.most_instances;
	encoded.most_elements = e->x.most_elements;
	memcpy(encoded.computes, e->x.compute_pipelines, sizeof(encoded.computes));
	encoded.compute_count = e->kind == E_RENDER ? 0 : e->x.compute_pipeline_count;
	return e->kind == E_RENDER ? e->x.pipeline.number : e->x.compute_pipeline;
}

// A submit of one pass is queued with this stamp. Under winemetal's lock.
void wm_passprof_queued(uint64_t stamp, uint32_t pipeline)
{
	unsigned slot = (unsigned)(stamp % FLIGHTS);

	if (!on())
		return;
	flights[slot].stamp = stamp;
	flights[slot].pipeline = pipeline < MOST_NUMBERS ? pipeline : 0;
	flights[slot].queued = now();
	flights[slot].shape = encoded;
}

// The device has finished it. Under winemetal's lock.
void wm_passprof_retired(uint64_t stamp)
{
	unsigned slot = (unsigned)(stamp % FLIGHTS);
	struct pipeline_time *p;
	LONGLONG end, begun;
	uint64_t us;

	if (!on() || flights[slot].stamp != stamp)
		return;
	end = now();
	begun = flights[slot].queued > last_end ? flights[slot].queued : last_end;
	last_end = end;
	us = (uint64_t)((end - begun) * 1000000 / frequency);
	p = &pipelines[flights[slot].pipeline];
	p->passes++;
	p->us += us;
	if (us > p->most_us) {
		p->most_us = us;
		p->slowest = flights[slot].shape;
	}
	// A pass of over a second is kept for the Mac to read, with the submits
	// before it (RUXN_KEEP_STUCK=FOLDER, wm_refused.c; twice a process).
	if (us > 1000000)
		wm_stuck_write(stamp, 0, stamp, 0);
	trail[trail_next % TRAIL].pipeline = flights[slot].pipeline;
	trail[trail_next++ % TRAIL].us = us > 0xffffffffu ? 0xffffffffu : (uint32_t)us;
}

// The file again: the pipelines that took the most time so far.
void wm_passprof_say(void)
{
	static uint32_t order[SAID];
	FILE *file;
	uint64_t all_us = 0, all_passes = 0;
	unsigned count = 0, i, j;
	uint32_t n;

	if (!on())
		return;
	for (n = 0; n < MOST_NUMBERS; n++) {
		const struct pipeline_time *p = &pipelines[n];

		if (!p->passes)
			continue;
		all_us += p->us;
		all_passes += p->passes;
		for (i = count; i > 0 && pipelines[order[i - 1]].us < p->us; i--)
			if (i < SAID)
				order[i] = order[i - 1];
		if (i < SAID)
			order[i] = n;
		if (count < SAID)
			count++;
	}
	file = fopen(path, "w");
	if (!file)
		return;
	fprintf(file, "%llu passes, %llu ms in all; pipeline 0 is a pass with none (a blit pass)\r\n",
		(unsigned long long)all_passes, (unsigned long long)(all_us / 1000));
	for (j = 0; j < count; j++) {
		const struct pipeline_time *p = &pipelines[order[j]];

		fprintf(file, "pipeline %u: %llu passes, %llu ms, %llu us each, at most %llu ms (that one: target %u x %u, "
			"%u commands, %u draws, %u of them indirect, at most %u instances and %u vertices or indices in a "
			"direct one); shaders %016llx %016llx\r\n",
			order[j], (unsigned long long)p->passes, (unsigned long long)(p->us / 1000),
			(unsigned long long)(p->us / p->passes), (unsigned long long)(p->most_us / 1000),
			p->slowest.width, p->slowest.height, p->slowest.commands, p->slowest.draws,
			p->slowest.indirect_draws, p->slowest.most_instances, p->slowest.most_elements,
			(unsigned long long)p->shaders[0], (unsigned long long)p->shaders[1]);
		if (p->slowest.compute_count > 1) {
			fprintf(file, "    that pass's %u compute pipelines in order:", p->slowest.compute_count);
			for (i = 0; i < p->slowest.compute_count && i < 8; i++)
				fprintf(file, " %u:%016llx", p->slowest.computes[i],
					(unsigned long long)pipelines[p->slowest.computes[i] % MOST_NUMBERS].shaders[0]);
			fprintf(file, "\r\n");
		}
	}
	// The passes last finished, oldest first: pipeline, the low half of its
	// first shader's name, microseconds. Ones under 300 us are left out
	// (a count says how many).
	fprintf(file, "the last %u passes in order (pipeline:shader:us, +N for N short ones between):\r\n", TRAIL);
	for (i = 0, j = 0; i < TRAIL && i < trail_next; i++) {
		unsigned at = (trail_next - (trail_next < TRAIL ? trail_next : TRAIL) + i) % TRAIL;

		if (trail[at].us < 300) {
			j++;
			continue;
		}
		if (j)
			fprintf(file, "+%u ", j);
		j = 0;
		fprintf(file, "%u:%08x:%u ", trail[at].pipeline, (unsigned)pipelines[trail[at].pipeline].shaders[0], trail[at].us);
	}
	fprintf(file, "\r\n");
	fclose(file);
}
