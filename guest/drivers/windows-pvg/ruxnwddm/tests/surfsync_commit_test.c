// SPDX-License-Identifier: MIT
//
// Host C11 unit test for Local\RuxnSurfSync2 v2 slot ABI layout and
// commit-time pending/credit accounting (umd_surfsync.c).
// From ruxnwddm, run:
//   cc -std=c11 -Wall -Wextra -Werror tests/surfsync_commit_test.c -o /tmp/surfsync-test && /tmp/surfsync-test

#include <assert.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define SURFSYNC_READ_MASK	0x0000FFFF
#define SURFSYNC_WRITE_MASK	0x7FFF0000
#define SURFSYNC_WRITE_ONE	0x00010000

struct surfsync_slot_abi {
	int64_t token;			//  0
	int32_t state;			//  8
	int32_t read_pid;		// 12
	int32_t write_pid;		// 16
	uint32_t read_ms;		// 20
	uint32_t write_ms;		// 24
	uint32_t last_ms;		// 28
	int32_t gpu_pending;		// 32
	uint32_t reserved[7];		// 36..63
	int32_t gpu_seq;		// 64
	uint32_t write_ctx;		// 68
	uint32_t write_serial;		// 72
	uint32_t write_epoch;		// 76
	uint64_t write_commit;		// 80
	uint32_t read_ctx;		// 88
	uint32_t read_serial;		// 92
	uint32_t read_epoch;		// 96
	uint32_t gpu_pad0;		// 100
	uint64_t read_commit;		// 104
	int32_t gpu_owner_pid;		// 112
	uint32_t write_queue;		// 116
	uint32_t read_queue;		// 120
	uint32_t gpu_reserved[1];	// 124..127
};

_Static_assert(sizeof(struct surfsync_slot_abi) == 128, "slot size");
_Static_assert(offsetof(struct surfsync_slot_abi, gpu_pending) == 32, "gpu_pending offset");
_Static_assert(offsetof(struct surfsync_slot_abi, gpu_seq) == 64, "gpu_seq offset");
_Static_assert(offsetof(struct surfsync_slot_abi, write_commit) == 80, "write_commit offset");
_Static_assert(offsetof(struct surfsync_slot_abi, read_commit) == 104, "read_commit offset");
_Static_assert(offsetof(struct surfsync_slot_abi, write_queue) == 116, "write_queue offset");
_Static_assert(offsetof(struct surfsync_slot_abi, read_queue) == 120, "read_queue offset");

struct local_dir_state {
	int32_t gpu_holds;
	int32_t gpu_committed;
};

static int try_dec(int32_t *v)
{
	if (*v <= 0)
		return 0;
	(*v)--;
	return 1;
}

static void sim_begin(struct surfsync_slot_abi *s, struct local_dir_state *l, int is_write)
{
	s->gpu_pending += is_write ? SURFSYNC_WRITE_ONE : 1;
	l->gpu_holds++;
}

static void sim_commit(struct surfsync_slot_abi *s, struct local_dir_state *l, int is_write, uint64_t cno)
{
	if (is_write)
		s->write_commit = cno;
	else
		s->read_commit = cno;
	if (try_dec(&l->gpu_holds)) {
		s->gpu_pending -= is_write ? SURFSYNC_WRITE_ONE : 1;
		l->gpu_committed++;
	}
}

static void sim_end(struct surfsync_slot_abi *s, struct local_dir_state *l, int is_write)
{
	if (try_dec(&l->gpu_committed))
		return;
	if (try_dec(&l->gpu_holds))
		s->gpu_pending -= is_write ? SURFSYNC_WRITE_ONE : 1;
}

static void test_pipelined_frames(void)
{
	struct surfsync_slot_abi s;
	struct local_dir_state dwm = {0};

	memset(&s, 0, sizeof(s));
	// Frame F begins, commits (releasing gpu_pending), then Frame F+1 begins
	// BEFORE Frame F's GPU completion calls read_end.
	sim_begin(&s, &dwm, 0);
	assert((s.gpu_pending & SURFSYNC_READ_MASK) == 1);
	sim_commit(&s, &dwm, 0, 100);
	assert((s.gpu_pending & SURFSYNC_READ_MASK) == 0);
	assert(s.read_commit == 100);

	sim_begin(&s, &dwm, 0);
	assert((s.gpu_pending & SURFSYNC_READ_MASK) == 1);

	// Frame F GPU completion arrives late: must NOT clear Frame F+1's pending bit.
	sim_end(&s, &dwm, 0);
	assert((s.gpu_pending & SURFSYNC_READ_MASK) == 1);
	assert(dwm.gpu_holds == 1 && dwm.gpu_committed == 0);

	// Frame F+1 commits and finishes.
	sim_commit(&s, &dwm, 0, 101);
	assert((s.gpu_pending & SURFSYNC_READ_MASK) == 0);
	assert(s.read_commit == 101);
	sim_end(&s, &dwm, 0);
	assert((s.gpu_pending & SURFSYNC_READ_MASK) == 0);
	assert(dwm.gpu_holds == 0 && dwm.gpu_committed == 0);
}

static void test_noop_frame_cleanup(void)
{
	struct surfsync_slot_abi s;
	struct local_dir_state app = {0};

	memset(&s, 0, sizeof(s));
	// Frame binds surface but issues zero GPU work, so wm_kosm_cb_commit never fires.
	sim_begin(&s, &app, 1);
	assert(((s.gpu_pending & SURFSYNC_WRITE_MASK) >> 16) == 1);
	sim_end(&s, &app, 1);
	assert((s.gpu_pending & SURFSYNC_WRITE_MASK) == 0);
	assert(app.gpu_holds == 0 && app.gpu_committed == 0);
}

static void test_multi_cl_d3d12_frame(void)
{
	struct surfsync_slot_abi s;
	struct local_dir_state app = {0};

	memset(&s, 0, sizeof(s));
	// CL1 acquires, CL2 rearms before CL1 commits.
	sim_begin(&s, &app, 1);
	sim_begin(&s, &app, 1);
	assert(((s.gpu_pending & SURFSYNC_WRITE_MASK) >> 16) == 2);

	// CL1 commits: writer stays pending so DWM waits for CL2.
	sim_commit(&s, &app, 1, 50);
	assert(((s.gpu_pending & SURFSYNC_WRITE_MASK) >> 16) == 1);
	assert(s.write_commit == 50);

	// CL2 commits: publishes final commit 51 and clears writer pending.
	sim_commit(&s, &app, 1, 51);
	assert((s.gpu_pending & SURFSYNC_WRITE_MASK) == 0);
	assert(s.write_commit == 51);

	// Present releases both holds cleanly.
	sim_end(&s, &app, 1);
	sim_end(&s, &app, 1);
	assert(app.gpu_holds == 0 && app.gpu_committed == 0);
}

struct show_cache {
	uint64_t token;
	uint32_t serial, epoch;
	uint64_t commit;
};

struct kernel_surface_commit {
	uint32_t ctx, serial, queue;
	uint64_t commit_no;
	uint32_t escape_calls;
};

static int sim_publish_tuple(struct surfsync_slot_abi *s, int is_write,
			     uint32_t ctx, uint32_t queue, uint32_t serial,
			     uint32_t epoch, uint64_t cno, uint32_t now_ms)
{
	uint32_t ectx = is_write ? s->write_ctx : s->read_ctx;
	uint32_t equeue = is_write ? s->write_queue : s->read_queue;
	uint32_t eserial = is_write ? s->write_serial : s->read_serial;
	uint32_t eepoch = is_write ? s->write_epoch : s->read_epoch;
	uint64_t ecno = is_write ? s->write_commit : s->read_commit;

	if (ecno != 0 && eserial != 0 &&
	    ectx == ctx && equeue == queue && eserial == serial && eepoch == epoch && cno <= ecno) {
		s->last_ms = now_ms ? now_ms : 1u;
		return 1;
	}
	if (is_write) {
		s->write_ctx = ctx;
		s->write_queue = queue;
		s->write_serial = serial;
		s->write_epoch = epoch;
		s->write_commit = cno;
	} else {
		s->read_ctx = ctx;
		s->read_queue = queue;
		s->read_serial = serial;
		s->read_epoch = epoch;
		s->read_commit = cno;
	}
	s->last_ms = now_ms ? now_ms : 1u;
	return 0;
}

static void sim_kernel_commit_escape(struct kernel_surface_commit *k, uint32_t ctx,
				     uint32_t serial, uint32_t queue, uint64_t cno)
{
	k->escape_calls++;
	if (!(k->ctx == ctx && k->serial == serial && k->queue == queue && cno <= k->commit_no)) {
		k->ctx = ctx;
		k->serial = serial;
		k->queue = queue;
		k->commit_no = cno;
	}
}

static int sim_mark_dedup(struct show_cache *c, struct kernel_surface_commit *k,
			  uint64_t token, uint32_t ctx, uint32_t serial, uint32_t epoch,
			  uint64_t cno, int slot_unchanged)
{
	if (slot_unchanged &&
	    c->token == token && c->serial == serial && c->epoch == epoch && cno <= c->commit)
		return 0;
	sim_kernel_commit_escape(k, ctx, serial, 0, cno);
	if (c->token != token || c->serial != serial || c->epoch != epoch || cno > c->commit) {
		c->token = token;
		c->serial = serial;
		c->epoch = epoch;
		c->commit = cno;
	}
	return 1;
}

static void test_cross_process_writer_switch_and_liveness(void)
{
	struct surfsync_slot_abi s;
	struct show_cache cache_a = {0}, cache_b = {0};
	struct kernel_surface_commit kern = {0};
	const uint64_t tok = 0x12345678ull;
	int unchanged;

	memset(&s, 0, sizeof(s));
	s.token = (int64_t)tok;

	// Process A publishes commit 100 at t=1000.
	unchanged = sim_publish_tuple(&s, 1, 1, 0, 10, 1, 100, 1000);
	assert(!unchanged && s.last_ms == 1000);
	assert(sim_mark_dedup(&cache_a, &kern, tok, 1, 10, 1, 100, unchanged) == 1);
	assert(kern.ctx == 1 && kern.serial == 10 && kern.commit_no == 100 && kern.escape_calls == 1);

	// Same process re-publishes commit 100 at t=2500: slot_unchanged=1, last_ms refreshed,
	// and kernel escape is deduplicated.
	unchanged = sim_publish_tuple(&s, 1, 1, 0, 10, 1, 100, 2500);
	assert(unchanged && s.last_ms == 2500);
	assert(sim_mark_dedup(&cache_a, &kern, tok, 1, 10, 1, 100, unchanged) == 0);
	assert(kern.escape_calls == 1);

	// Process B takes over the surface with a smaller commit_no (5) at t=2600.
	unchanged = sim_publish_tuple(&s, 1, 2, 0, 20, 1, 5, 2600);
	assert(!unchanged && s.last_ms == 2600);
	assert(sim_mark_dedup(&cache_b, &kern, tok, 2, 20, 1, 5, unchanged) == 1);
	assert(kern.ctx == 2 && kern.serial == 20 && kern.commit_no == 5 && kern.escape_calls == 2);

	// Process A re-publishes commit 100 (same as its local cache_a) at t=2700:
	// because Process B overwrote the shared slot, slot_unchanged must be 0 and
	// Process A must NOT skip updating the kernel's writer tuple back to A!
	unchanged = sim_publish_tuple(&s, 1, 1, 0, 10, 1, 100, 2700);
	assert(!unchanged && s.last_ms == 2700);
	assert(sim_mark_dedup(&cache_a, &kern, tok, 1, 10, 1, 100, unchanged) == 1);
	assert(kern.ctx == 1 && kern.serial == 10 && kern.commit_no == 100 && kern.escape_calls == 3);

	// Out-of-order same-process kernel escape with commit_no <= 100 must NOT regress.
	sim_kernel_commit_escape(&kern, 1, 10, 0, 99);
	assert(kern.ctx == 1 && kern.serial == 10 && kern.commit_no == 100);
	sim_kernel_commit_escape(&kern, 1, 10, 0, 100);
	assert(kern.ctx == 1 && kern.serial == 10 && kern.commit_no == 100);
	// Higher same-process commit_no advances cleanly.
	sim_kernel_commit_escape(&kern, 1, 10, 0, 101);
	assert(kern.ctx == 1 && kern.serial == 10 && kern.commit_no == 101);
}

int main(void)
{
	test_pipelined_frames();
	test_noop_frame_cleanup();
	test_multi_cl_d3d12_frame();
	test_cross_process_writer_switch_and_liveness();
	printf("surfsync_commit_test: PASS\n");
	return 0;
}
