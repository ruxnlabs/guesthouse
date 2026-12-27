// SPDX-License-Identifier: MIT
// The staging ring against a Mac that reads late, and against one that has read
// everything. From dxmt-win, run:
//   cc -std=c11 -Wall -Wextra -Werror -I. -I../ruxnwddm tests/stage_test.c -o /tmp/stage-test && /tmp/stage-test
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "kosm_protocol.h"
#include "wm_kosm_stage.h"

#define RING 4096u	// of records: short, so that gaps at its end are common

static uint64_t ring_head, consumed;
static struct wm_stage stage;

// As wm_kosm_ring_write: a record that does not fit before the end begins at 0.
static void record(uint32_t bytes)
{
	uint32_t left = RING - (uint32_t)(ring_head % RING);

	if (bytes > left)
		ring_head += left;
	ring_head += bytes;
}

// What the Mac has still to read.
static struct { uint32_t start, end; uint64_t from, behind; } live[WM_STAGE_RECS];
static unsigned live_count;

static void drop_consumed(void)
{
	unsigned keep = 0;

	for (unsigned i = 0; i < live_count; i++)
		if (live[i].behind > consumed)
			live[keep++] = live[i];
	live_count = keep;
}

static void library(uint32_t size, uint32_t record_bytes)
{
	uint32_t offset;
	uint64_t until;

	for (;;) {
		enum wm_stage_answer a = wm_stage_put(&stage, size, consumed, &offset, &until);

		assert(a != WM_STAGE_NEVER);
		if (a == WM_STAGE_PUT)
			break;
		// The Mac can only get as far as the ring is written.
		assert(until <= ring_head);
		assert(until > consumed);
		consumed = until;
	}
	drop_consumed();
	assert(!(offset % 64) && offset + size <= stage.size);
	for (unsigned i = 0; i < live_count; i++)
		assert(offset + size <= live[i].start || live[i].end <= offset);
	uint64_t from = ring_head;

	record(record_bytes);
	wm_stage_written(&stage, ring_head);
	live[live_count].start = offset;
	live[live_count].end = offset + size;
	live[live_count].from = from;
	live[live_count++].behind = ring_head;
}

static void fresh(uint32_t size)
{
	memset(&stage, 0, sizeof(stage));
	stage.size = size;
	ring_head = consumed = 1024;
	live_count = 0;
}

int main(void)
{
	const uint32_t lib = sizeof(struct kosm_create_library), fn = sizeof(struct kosm_create_function) + 8;
	uint32_t offset;
	uint64_t until;

	// Two libraries of 1.5 MiB behind 3 MiB, with nothing else in the ring:
	// the second waits for the first one's record of 36 bytes, no further.
	fresh(4u << 20);
	library(3u << 20, lib);
	consumed = ring_head;
	library(1536u << 10, lib);
	record(fn);
	library(1638u << 10, lib);
	library(1638u << 10, lib);

	// One as large as the ring, alone. A larger one never fits.
	fresh(1u << 20);
	library(1u << 20, lib);
	library(1u << 20, lib);
	assert(wm_stage_put(&stage, (1u << 20) + 1, consumed, &offset, &until) == WM_STAGE_NEVER);
	assert(wm_stage_put(&stage, UINT32_MAX, consumed, &offset, &until) == WM_STAGE_NEVER);
	assert(wm_stage_put(&stage, 0, consumed, &offset, &until) == WM_STAGE_NEVER);

	// A record that could not be written takes nothing.
	fresh(4096);
	for (int i = 0; i < 100; i++) {
		assert(wm_stage_put(&stage, 4096, consumed, &offset, &until) == WM_STAGE_PUT && !offset);
		wm_stage_written(&stage, 0);
	}
	library(1024, lib);
	assert(wm_stage_put(&stage, 2048, consumed, &offset, &until) == WM_STAGE_PUT && offset == 1024);
	wm_stage_written(&stage, 0);
	assert(wm_stage_put(&stage, 3072, consumed, &offset, &until) == WM_STAGE_PUT && offset == 1024);

	// More records than there are places for.
	fresh(1u << 20);
	for (unsigned i = 0; i < 3 * WM_STAGE_RECS; i++)
		library(1, lib);

	// Any sizes, a Mac that is behind by any amount, gaps in the ring.
	srand(1);
	fresh(64u << 10);
	for (unsigned i = 0; i < 300000; i++) {
		library(1 + (uint32_t)rand() % (rand() % 8 ? 8000 : 65000), rand() % 3 ? lib : fn + 4 * (rand() % 30));
		if (!(rand() % 4) && live_count)
			consumed = live[(unsigned)rand() % live_count].behind;
		if (!(rand() % 50))
			consumed = ring_head;
	}
	printf("stage_test: PASS\n");
	return 0;
}
