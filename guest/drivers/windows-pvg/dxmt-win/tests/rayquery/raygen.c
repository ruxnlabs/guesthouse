// SPDX-License-Identifier: MIT
// The kernel of all shaders and those for one, on the same rays: the same
// marks in the same order. Metal's query is a script here, a new one for each
// ray: some triangles, opaque or not, of which the ray's flags hide a part.
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef float float3 __attribute__((ext_vector_type(3)));
typedef float float2 __attribute__((ext_vector_type(2)));

struct dispatch {
	uint64_t raygen, raygen_size, miss, miss_size, miss_stride, hit, hit_size, hit_stride, callable[3];
	uint32_t extent[3], pad;
	uint32_t foreign, after;
};
_Static_assert(__builtin_offsetof(struct dispatch, foreign) == 104, "PVG_DXR_FOREIGN");

struct args {
	void *scene;
	uint32_t *out;
	struct dispatch *dispatch;
};

#define KERNELS(X) X(all) X(Full) X(Shadow) X(Opaque) X(Dynamic) X(Partly) X(Endless) X(Clear) X(Inline)
#define DECLARE(name) extern void run_##name(struct args *), run_##name##_shared(struct args *);
KERNELS(DECLARE)

struct triangle {
	bool opaque;
	uint32_t instance, geometry, primitive;
};
struct query {
	bool used, traced, over, hit;
	uint32_t flags, count, at;
	struct triangle tri[4], best;
};
static struct query queries[64];
static uint32_t seed, rays, thread, faults;

static uint32_t mix(uint32_t a, uint32_t b)
{
	uint32_t h = a * 2654435761u ^ (b + 0x9e3779b9u) * 2246822519u;

	h ^= h >> 15;
	h *= 3266489917u;
	return h ^ h >> 13;
}

uint32_t mock_get_global_id(uint32_t axis) { return axis ? 0 : thread; }

struct query *mock_allocate(void)
{
	for (unsigned i = 0; i < 64; i++)
		if (!queries[i].used) {
			queries[i] = (struct query){.used = true};
			return &queries[i];
		}
	assert(!"too many queries");
	return NULL;
}

void mock_deallocate(struct query *q) { q->used = false; }

void mock_reset(struct query *q, float3 origin, float3 direction, float tmin, float tmax, void *scene, uint32_t mask,
		uint32_t zero, uint32_t cull, uint32_t skip, uint32_t cull_opacity, uint32_t opacity, uint32_t a,
		uint32_t b, uint32_t c, uint32_t d, bool e, bool first)
{
	uint32_t r = mix(seed, rays++);

	(void)origin, (void)direction, (void)tmin, (void)tmax, (void)scene, (void)zero, (void)cull, (void)skip;
	(void)a, (void)b, (void)c, (void)d, (void)e;
	faults += mask != 255 || !q->used || opacity > 3;
	*q = (struct query){.used = true, .traced = true, .flags = opacity | first << 2 | cull_opacity << 6, .count = r % 5};
	for (unsigned i = 0; i < q->count; i++) {
		uint32_t t = mix(r, i);

		q->tri[i] = (struct triangle){t & 1, t >> 1 & 1, t >> 2 & 1, t >> 3 & 15};
	}
}

static void commit(struct query *q)
{
	q->best = q->tri[q->at - 1];
	q->hit = true;
	if (q->flags & 4)
		q->over = true;
}

bool mock_next(struct query *q)
{
	faults += !q->traced;
	while (!q->over && q->at < q->count) {
		struct triangle t = q->tri[q->at++];
		bool opaque = q->flags & 1 ? true : q->flags & 2 ? false : t.opaque;

		if (q->flags & (opaque ? 0x40 : 0x80))
			continue;
		if (!opaque)
			return true;
		commit(q);
	}
	q->over = true;
	return false;
}

static struct triangle *candidate(struct query *q)
{
	faults += !q->traced || q->over || !q->at;
	return &q->tri[q->at ? q->at - 1 : 0];
}

static struct triangle *committed(struct query *q)
{
	faults += !q->traced || !q->hit;
	return &q->best;
}

void mock_commit_triangle_intersection(struct query *q)
{
	candidate(q);
	commit(q);
}

void mock_abort(struct query *q) { q->over = true; }
uint32_t mock_get_candidate_intersection_type(struct query *q) { candidate(q); return 1; }
uint32_t mock_get_committed_intersection_type(struct query *q) { faults += !q->traced; return q->hit; }
uint32_t mock_get_candidate_instance_id(struct query *q) { return candidate(q)->instance; }
uint32_t mock_get_candidate_geometry_id(struct query *q) { return candidate(q)->geometry; }
uint32_t mock_get_candidate_primitive_id(struct query *q) { return candidate(q)->primitive; }
uint32_t mock_get_committed_instance_id(struct query *q) { return committed(q)->instance; }
uint32_t mock_get_committed_geometry_id(struct query *q) { return committed(q)->geometry; }
uint32_t mock_get_committed_primitive_id(struct query *q) { return committed(q)->primitive; }
float mock_get_candidate_triangle_distance(struct query *q) { candidate(q); return 1 + q->at; }
float mock_get_committed_distance(struct query *q) { return 100 + committed(q)->primitive; }
bool mock_is_candidate_triangle_front_facing(struct query *q) { candidate(q); return true; }
float2 mock_get_candidate_triangle_barycentric_coord(struct query *q) { candidate(q); return (float2){.25f, .25f}; }
float2 mock_get_committed_triangle_barycentric_coord(struct query *q) { committed(q); return (float2){.25f, .25f}; }

static uint32_t selector(const char *p)
{
	uint32_t v = 2166136261u;

	if (!*p)
		return 0;
	while (*p)
		v = (v ^ (unsigned char)*p++) * 16777619u;
	return v;
}

struct result {
	uint32_t out[4], rays, foreign;
};

static struct result run(void (*kernel)(struct args *), const char *record, uint32_t with, uint32_t x)
{
	// Hit records: closest, any-hit, intersection, group; ClosestB's constant at byte 32
	static const char *const hits[4][2] = {{"ClosestA", "AnyA"}, {"ClosestB", "AnyB"}, {"ClosestB", "AnyA"}, {"", ""}};
	uint32_t raygen[8] = {selector(record)}, miss[2][8] = {{selector("MissA")}, {selector("MissB")}};
	uint32_t hit[4][16] = {{0}}, call[8] = {selector("CallA")}, scene[32] = {0};
	struct result r = {0};
	struct dispatch d = {
		.raygen = (uintptr_t)raygen, .raygen_size = 32,
		.miss = (uintptr_t)miss, .miss_size = sizeof(miss), .miss_stride = 32,
		.hit = (uintptr_t)hit, .hit_size = sizeof(hit), .hit_stride = 64,
		.callable = {(uintptr_t)call, 32, 32}, .extent = {32, 1, 1}, .after = 77,
	};
	struct args args = {scene, r.out, &d};
	uint64_t id = 1;

	for (unsigned i = 0; i < 4; i++) {
		hit[i][0] = selector(hits[i][0]);
		hit[i][1] = selector(hits[i][1]);
		hit[i][8] = 1000 + i;
	}
	memcpy(&scene[2], &id, sizeof(id));	// the structure's resource ID
	scene[17] = 2;				// the second instance's part of the record index
	seed = with;
	thread = x;
	rays = 0;
	kernel(&args);
	r.rays = rays;
	r.foreign = d.foreign;
	faults += d.after != 77;
	return r;
}

int main(void)
{
#define ROW(name) {#name, {run_##name, run_##name##_shared}},
	static const struct { const char *name; void (*run[2])(struct args *); } kernels[] = {KERNELS(ROW)};
	enum { Count = sizeof(kernels) / sizeof(*kernels), Endless = 6, Clear, Inline };
	unsigned failed = 0, different[Count] = {0}, most = 0, cases = 0;
	uint32_t last[Count] = {0};

	for (unsigned k = 1; k < Count; k++)
		for (uint32_t i = 0; i < (k == Endless ? 50 : 10000); i++) {
			struct result all = run(kernels[0].run[0], kernels[k].name, i, i % 32);
			struct result one[3] = {run(kernels[k].run[0], kernels[k].name, i, i % 32),
						run(kernels[k].run[1], kernels[k].name, i, i % 32),
						run(kernels[0].run[1], kernels[k].name, i, i % 32)};

			for (unsigned j = 0; j < 3; j++, cases++) {
				struct result r = one[j];

				if (!memcmp(&all, &r, sizeof(all)) && !all.foreign && all.out[0] == k)
					continue;
				if (failed++ < 5)
					printf("FAIL %s, form %u, scene %u: %u %u %u %u after %u rays, all in one %u %u %u %u after %u\n",
					       kernels[k].name, j, i, r.out[0], r.out[1], r.out[2], r.out[3], r.rays,
					       all.out[0], all.out[1], all.out[2], all.out[3], all.rays);
			}
			// A query is new each time round its loop.
			if (k == Inline && all.out[3] && failed++ < 5)
				printf("FAIL Inline, scene %u: a new query knows a hit\n", i);
			different[k] += all.out[1] != last[k];
			last[k] = all.out[1];
			most = all.rays > most ? all.rays : most;
		}
	// A record of another shader, of none and of one nobody knows
	for (unsigned k = 1; k < 2 * Count; k++)
		for (unsigned j = 0; j < Count + 2; j++) {
			const char *record = j < Count ? kernels[j].name : j == Count ? "" : "MissA";
			struct result r = run(kernels[k / 2].run[k % 2], record, 1, 1);
			bool ran = r.rays || r.out[0];

			if (k < 2 ? (!j || j >= Count) && (ran || r.foreign) : j != k / 2 && (r.foreign != 1 || ran))
				failed++, printf("FAIL %s ran with the record of %s\n", kernels[k / 2].name, record);
		}
	// The scenes must be able to tell shaders apart.
	for (unsigned k = 1; k < Count; k++)
		if (k != Clear && different[k] < (k == Endless ? 40 : 2500))
			failed++, printf("FAIL %s gave only %u different values\n", kernels[k].name, different[k]);
	if (faults)
		failed++, printf("FAIL %u calls Metal does not define\n", faults);
	printf("raygen: %s, %u launches in both kernels, up to %u rays each\n", failed ? "FAIL" : "ok", cases, most);
	return failed != 0;
}
