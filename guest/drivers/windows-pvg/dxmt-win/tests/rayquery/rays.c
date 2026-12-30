// SPDX-License-Identifier: MIT
// Rays outside what DXR allows must be a miss without a Metal query, in a
// RayQuery and in TraceRay. Every other ray must reach Metal.
#include <assert.h>
#include <float.h>
#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

struct ray {
	float origin[3], tmin, direction[3], tmax;
};

// The dispatch that airconv's ray kernels read: address and size of the
// ray-generation record, then the miss table, and the extent at byte 88.
struct dispatch {
	uint64_t raygen, raygen_size, miss, miss_size, miss_stride, hit[3], callable[3];
	uint32_t extent[3];
};

struct args {
	void *scene;
	uint32_t *out;
	struct dispatch *dispatch;
};

extern void cs_main(struct args *);
static unsigned query, resets, calls, faults;

uint32_t mock_get_global_id(uint32_t axis) { return axis & 0; }
void *mock_allocate(void) { return &query; }
void mock_deallocate(void *q) { (void)q; }
void mock_reset(void *q, void *as) { resets++; faults += q != &query || as != &query; }
void mock_other(void *q) { (void)q; calls++; faults += !resets; }
bool mock_next(void *q) { mock_other(q); return false; }
uint32_t mock_get_committed_intersection_type(void *q) { mock_other(q); return 0; }
uint32_t mock_get_candidate_intersection_type(void *q) { mock_other(q); return 0; }
uint32_t mock_get_candidate_instance_id(void *q) { mock_other(q); faults++; return 0; }
float mock_get_committed_distance(void *q) { mock_other(q); faults++; return 0; }

static uint32_t selector(const char *p)
{
	uint32_t v = 2166136261u;

	while (*p)
		v = (v ^ (unsigned char)*p++) * 16777619u;
	return v;
}

static unsigned cases, failed;

static void check(struct ray r, bool valid, const char *what)
{
	uint64_t header[32] = {0, (uintptr_t)&query};
	uint32_t out[16] = {0}, raygen[8] = {selector("Generate")}, miss[8] = {selector("Miss")}, tmax;
	struct dispatch d = {.raygen = (uintptr_t)raygen, .raygen_size = 32, .miss = (uintptr_t)miss,
			     .miss_size = 32, .miss_stride = 32, .extent = {1, 1, 1}};
	struct args args = {header, out, &d};

	static_assert(sizeof(r) == 32 && offsetof(struct dispatch, extent) == 88, "layout");
	memcpy(out, &r, sizeof(r));
	memcpy(&tmax, &r.tmax, 4);
	resets = calls = faults = 0;
	cs_main(&args);
	// The pipeline's miss shader ran, or the query says miss, at TMax.
	bool missed = PIPELINE ? out[8] == 1 : out[8] == tmax && out[9] == 0 && out[10] == 1;
	bool ok = missed && !faults && resets == valid && !calls == !valid;

	cases++;
	failed += !ok;
	if (!ok)
		printf("FAIL %s: %u traced, %u calls, %u undefined, %s\n", what, resets, calls, faults,
		       missed ? "missed" : "no miss");
}

int main(void)
{
	const struct ray good = {{1, 2, 3}, 0, {0, 0, -1}, 4};
	const float bad[] = {NAN, -NAN, INFINITY, -INFINITY};
	const float extents[][2] = {{0, 4}, {.5f, 4}, {0, INFINITY}, {2, 2}, {0, 0}, {-0.f, 4}, {0, -0.f}, {-0.f, -0.f},
				    {FLT_TRUE_MIN, FLT_MIN}, {FLT_MAX, INFINITY}};
	const float refused[][2] = {{NAN, 4}, {-NAN, 4}, {INFINITY, 4}, {INFINITY, INFINITY}, {-INFINITY, 4}, {-1, 4},
				    {-FLT_TRUE_MIN, 4}, {5, 4}, {4.0000005f, 4}, {FLT_TRUE_MIN, 0}, {0, NAN}, {0, -NAN},
				    {0, -1}, {0, -INFINITY}, {-2, -1}, {NAN, NAN}, {-INFINITY, INFINITY}};
	const float edges[] = {0, -0.f, FLT_TRUE_MIN, -FLT_MAX, FLT_MAX, 1};
	struct ray r;
	char what[64];

	for (unsigned i = 0; i < sizeof(extents) / 8; i++) {
		r = good, r.tmin = extents[i][0], r.tmax = extents[i][1];
		snprintf(what, sizeof(what), "extent %g to %g", r.tmin, r.tmax);
		check(r, true, what);
	}
	for (unsigned i = 0; i < sizeof(refused) / 8; i++) {
		r = good, r.tmin = refused[i][0], r.tmax = refused[i][1];
		snprintf(what, sizeof(what), "extent %g to %g", r.tmin, r.tmax);
		check(r, false, what);
	}
	for (unsigned axis = 0; axis < 6; axis++) {
		for (unsigned i = 0; i < sizeof(bad) / 4; i++) {
			r = good, *(axis < 3 ? &r.origin[axis] : &r.direction[axis - 3]) = bad[i];
			snprintf(what, sizeof(what), "%s.%c %g", axis < 3 ? "origin" : "direction", "xyz"[axis % 3], bad[i]);
			check(r, false, what);
		}
		for (unsigned i = 0; i < sizeof(edges) / 4; i++) {
			r = good, *(axis < 3 ? &r.origin[axis] : &r.direction[axis - 3]) = edges[i];
			snprintf(what, sizeof(what), "%s.%c %g", axis < 3 ? "origin" : "direction", "xyz"[axis % 3], edges[i]);
			check(r, true, what);
		}
	}
	printf("%s: %u rays, %u wrong\n", PIPELINE ? "TraceRay" : "RayQuery", cases, failed);
	return failed != 0;
}
