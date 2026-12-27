// SPDX-License-Identifier: MIT
// Metal's query as a state machine: what is undefined there fails here.
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <signal.h>
#include <unistd.h>

struct result {
	float first_t;
	uint32_t first_status;
	float second_t;
	uint32_t second_status;
};

struct args {
	void *scene;
	struct result *out;
};

extern void cs_main(struct args *);
static unsigned query, hits, resets, faults, candidate;
static char calls[256];
static unsigned count;
static enum { FRESH, READY, MISS, HIT } state;

static void record(void *q, char op, bool legal)
{
	assert(q == &query && count + 1 < sizeof(calls));
	calls[count++] = op;
	calls[count] = 0;
	faults += !legal;
}

uint32_t mock_get_global_id(uint32_t axis) { return axis; }

void *mock_allocate(void)
{
	record(&query, 'A', true);
	return &query;
}

void mock_deallocate(void *q) { record(q, 'F', true); }

void mock_reset(void *q, void *as)
{
	record(q, 'R', as == &query);
	state = READY;
}

bool mock_next(void *q)
{
	record(q, 'N', state != FRESH);
	state = (hits >> resets++) & 1 ? HIT : MISS;
	return false;
}

uint32_t mock_get_committed_intersection_type(void *q)
{
	record(q, 'S', state != FRESH);
	return state == HIT;
}

float mock_get_committed_distance(void *q)
{
	record(q, 'D', state == HIT);
	return 2.5f;
}

// No candidate here: Metal gives its instance no value, so it may be anything.
// An address made of it is not in the scene.
uint32_t mock_get_candidate_intersection_type(void *q)
{
	record(q, 'c', state != FRESH);
	return candidate;
}

uint32_t mock_get_candidate_instance_id(void *q)
{
	record(q, 'i', state != FRESH);
	return candidate ? 1 : 0x7ffffff0;
}

// Any other method of the query.
void mock_other(void *q) { record(q, 'X', state != FRESH); }

static void stray(int signal)
{
	static const char text[] = "FAIL a load from an instance that is no candidate\n";

	(void)signal;
	if (write(1, text, sizeof(text) - 1) < 0)
		_exit(2);
	_exit(1);
}

static bool check(void *scene, unsigned mask, const char *expected)
{
	struct result out = {0};
	void *table[4] = {scene};
	struct args args = {TABLE ? table : scene, &out};
	hits = mask;
	count = resets = faults = 0;
	state = FRESH;
	cs_main(&args);
	bool ok = !faults && (!expected || !strcmp(calls, expected));
	if (!READS)
		ok = ok && out.first_status == (mask & 1) && out.second_status == (mask >> 1) &&
		     out.first_t == (mask & 1 ? 2.5f : 4.f) && out.second_t == (mask & 2 ? 2.5f : 9.f);
	printf("%s %s hits %u: %s, %u undefined, T %g %g status %u %u%s%s\n", ok ? "ok  " : "FAIL",
	       !scene ? "null" : ((uint64_t *)scene)[1] ? "scene" : "no ID", mask, calls, faults,
	       out.first_t, out.second_t, out.first_status, out.second_status,
	       ok ? "" : ", expected ", ok || !expected ? "" : expected);
	return ok;
}

#if LOOP
// The second time round the query is new: a miss, no distance, static flags.
static bool check_loop(void *scene)
{
	struct { float t; uint32_t status, flags, written; } out[2] = {{0}};
	struct args args = {scene, (struct result *)out};

	hits = ~0u;
	count = resets = faults = 0;
	state = FRESH;
	cs_main(&args);
	bool ok = !faults && strchr(calls, 'R') == strrchr(calls, 'R') && out[0].status == 1 && out[0].t == 2.5f && !out[1].status && !out[1].t &&
		  out[0].flags == 513 && out[1].flags == 512 && out[1].written;
	printf("%s query in a loop: %s, status %u %u, T %g %g, flags %u %u\n", ok ? "ok  " : "FAIL", calls,
	       out[0].status, out[1].status, out[0].t, out[1].t, out[0].flags, out[1].flags);
	return ok;
}
#endif

int main(void)
{
	uint64_t header[32] = {0};
	signal(SIGSEGV, stray);
	signal(SIGBUS, stray);
#if LOOP
	header[1] = (uintptr_t)&query;
	return !check_loop(header);
#endif
	bool ok = check(NULL, 0, "AF");
	ok &= check(header, 0, "AF");
	header[1] = (uintptr_t)&query;
#if READS
	ok &= check(header, 0, NULL);
	candidate = 1;
	ok &= check(header, 0, NULL);
#else
	ok &= check(header, 0, "ARNSSRNSSF");
	ok &= check(header, 1, "ARNSDSRNSSF");
	ok &= check(header, 2, "ARNSSRNSDSF");
	ok &= check(header, 3, "ARNSDSRNSDSF");
#endif
	return !ok;
}
