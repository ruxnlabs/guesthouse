// SPDX-License-Identifier: MIT
// When the driver gives up on a GPU that finishes nothing, on a helper that
// hangs, and on an answer that does not come.
// From dxmt-win, run:
//   cc -std=c11 -Wall -Wextra -Werror -I. tests/stall_test.c -o /tmp/stall-test && /tmp/stall-test
#include <assert.h>
#include <stdio.h>

#include "wm_kosm_stall.h"

struct gpu {
	uint64_t now, completed, last, consumed, head;
};

static struct wm_commits commits;
static struct wm_stall stall;

static struct gpu fresh(void)
{
	commits = (struct wm_commits){0};
	stall = (struct wm_stall){0};
	return (struct gpu){.now = 5000000};
}

// As wm_kosm.c: the number first, then the record, which ends at `end`.
static void commit(struct gpu *g, uint32_t waits, uint64_t end)
{
	wm_commit_begin(&commits, g->last + 1, waits);
	g->last++;
	wm_commit_written(&commits, g->last, end);
	g->head = end;
}

static enum wm_stall_answer answer;

static bool look(struct gpu *g)
{
	answer = wm_stall_look(&stall, g->now, g->completed, g->last, g->consumed, g->head, &commits, WM_STALL_LIMIT_MS);
	return answer;
}

// Looks every 500 ms. The time until it gives up, or 0 within `most` ms.
static uint64_t run(struct gpu *g, uint64_t most)
{
	for (uint64_t t = 0; t <= most; t += 500, g->now += 500)
		if (look(g))
			return t;
	return 0;
}

// The Mac may build pipelines out of turn, for what is drawn: the oldest one,
// and with it what it has encoded, then stand still while commits end.
static void check_out_of_turn(void)
{
	struct gpu g = fresh();

	g.consumed = 100;
	for (unsigned i = 0; i < 3000; i++, g.now += 500) {	// 25 minutes
		commit(&g, 0, 200 + 64 * i);
		assert(!look(&g));
		g.completed = g.last;
	}
	// Then nothing ends any more: 600 s from there.
	commit(&g, 0, g.head + 64);
	assert(run(&g, 700000) >= WM_HELPER_LIMIT_MS && answer == WM_STALL_HELPER);
}

// The first look at a machine that has just started is no time waited.
static void check_first_look(void)
{
	struct wm_reply r = {0};

	assert(!wm_reply_late(&r, 1500, true, 1000) && !r.due_ms);
	assert(!wm_reply_late(&r, 2000, true, 1000) && r.due_ms == 500);
	assert(wm_reply_late(&r, 2500, true, 1000));
}

int main(void)
{
	struct gpu g = fresh();

	check_out_of_turn();
	check_first_look();
	g = fresh();

	// Nothing handed over: never, however long.
	assert(!run(&g, 100000));
	// An endless job: 10 s after its commit.
	g.consumed = 100;
	commit(&g, 0, 100);
	assert(run(&g, 60000) == 10000);

	// The clock of a commit behind a long one starts when that one ends.
	g = fresh();
	g.consumed = 200;
	commit(&g, 0, 100);
	commit(&g, 0, 200);
	assert(!run(&g, 9000));
	g.completed = 1;
	assert(!run(&g, 9000));
	g.completed = 2;
	assert(!run(&g, 50000));
	// The queue stood idle for long before the next commit.
	g.consumed = 300;
	commit(&g, 0, 300);
	assert(run(&g, 60000) == 10000);

	// Many short commits, never idle: no reason to stop.
	g = fresh();
	g.consumed = 1u << 30;
	commit(&g, 0, 10);
	for (unsigned i = 0; i < 2000; i++) {
		commit(&g, 0, 20 + i);
		assert(!run(&g, 1000));
		g.completed++;
	}

	// The Mac builds a pipeline for nearly ten minutes. That is no time of the GPU.
	g = fresh();
	g.consumed = 100;
	commit(&g, 0, 200);
	assert(!run(&g, 599000));
	// Encoded at last, then endless.
	g.consumed = 200;
	assert(run(&g, 60000) == 10000);
	// Later commits being encoded do not help the one that hangs.
	g = fresh();
	g.consumed = 200;
	commit(&g, 0, 200);
	for (int i = 0; i < 20; i++) {
		commit(&g, 0, 300 + 50 * i);
		assert(!look(&g));
		g.now += 500;
		g.consumed += 50;
	}
	assert(look(&g));

	// The number is given out and its record waits for room in a full ring,
	// behind that pipeline. An older commit's end is in the same place.
	for (uint64_t start = 0; start <= WM_COMMITS; start += WM_COMMITS) {
		g = fresh();
		for (uint64_t i = 0; i < start; i++)
			commit(&g, 0, 10);
		g.completed = g.last;
		g.consumed = 5000;
		wm_commit_begin(&commits, g.last + 1, 0);
		g.last++;
		assert(!run(&g, 60000));
		wm_commit_written(&commits, g.last, 6000);
		g.head = 6000;
		assert(!run(&g, 60000));
		g.consumed = 6000;
		assert(run(&g, 60000) == 10000);
	}

	// Waits for another program or the CPU: each takes 4 s of its own at most,
	// also when a thread that should signal stands in a debugger.
	g = fresh();
	g.consumed = 100;
	commit(&g, 1, 100);
	assert(run(&g, 60000) == 15000);
	g = fresh();
	g.consumed = 100;
	commit(&g, 3, 100);
	assert(!run(&g, 21000));	// 12 s of waits, 9 s of work
	// They count for the commit they stand in front of alone.
	g = fresh();
	g.consumed = 200;
	commit(&g, 9, 100);
	commit(&g, 0, 200);
	assert(!run(&g, 40000));
	g.completed = 1;
	assert(run(&g, 60000) == 10000);

	// The machine sleeps for an hour in the middle of a job.
	g = fresh();
	g.consumed = 100;
	commit(&g, 0, 100);
	assert(!run(&g, 3000));
	g.now += 3600000;
	assert(!run(&g, 5000));

	// The helper hangs without an end: ten minutes, whatever waits for it.
	g = fresh();
	g.consumed = 100;
	commit(&g, 0, 200);
	assert(run(&g, 3600000) == 600000 && answer == WM_STALL_HELPER);
	// So also with no commit on its way, as behind a library or a create.
	g = fresh();
	g.consumed = 100;
	g.head = 136;
	assert(run(&g, 3600000) == 600000 && answer == WM_STALL_HELPER);
	// More being written is no sign of life.
	g = fresh();
	g.consumed = 100;
	for (unsigned i = 0; i < 1200; i++, g.now += 500) {
		g.head += 200;
		assert(!look(&g));
	}
	assert(look(&g) && answer == WM_STALL_HELPER);
	// Builds of nine minutes each, one after the other, are.
	g = fresh();
	g.head = 1000;
	for (g.consumed = 0; g.consumed < 1000; g.consumed += 100)
		assert(!run(&g, 540000));
	assert(!run(&g, 3600000));
	// The machine sleeps for a day in the middle, and somebody pauses it often.
	g = fresh();
	g.head = 100;
	assert(!run(&g, 300000));
	g.now += 86400000;
	assert(!run(&g, 200000));
	for (unsigned i = 0; i < 1000; i++, g.now += 5000)
		assert(!look(&g));

	// An answer: late 8 s after the Mac has read the request, or when it was
	// busy with others for ten minutes. A pause is neither.
	struct wm_reply r = {0};
	uint64_t now = 5000000;
	for (unsigned i = 0; i < 500; i++, now += 1000)
		assert(!wm_reply_late(&r, now, false, 8000));
	now += 3600000;
	for (unsigned i = 0; i < 8; i++, now += 1000)
		assert(!wm_reply_late(&r, now, true, 8000));
	assert(wm_reply_late(&r, now, true, 8000));
	r = (struct wm_reply){0};
	for (unsigned i = 0; i < 600; i++, now += 1000)
		assert(!wm_reply_late(&r, now, false, 8000));
	assert(wm_reply_late(&r, now, false, 8000));

	// A lower limit, as a test with a job that does end would use.
	g = fresh();
	commit(&g, 0, 0);
	assert(!wm_stall_look(&stall, 5000, 0, 1, 0, 0, &commits, 1000));
	assert(!wm_stall_look(&stall, 5900, 0, 1, 0, 0, &commits, 1000));
	assert(wm_stall_look(&stall, 6000, 0, 1, 0, 0, &commits, 1000));
	printf("stall_test: PASS\n");
	return 0;
}
