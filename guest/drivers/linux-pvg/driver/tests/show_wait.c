// SPDX-License-Identifier: GPL-2.0
/* Run with sh tests/show_wait.sh. No kernel module or device required. */
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdio.h>
#define _KERNEL_MODE /* only the kernel ring records */
#include "kosm_protocol.h"

typedef uint32_t u32;
typedef uint64_t u64;
typedef int spinlock_t;
struct list_head { void *prev, *next; };
static const int kosm_fence_ops, foreign_ops;
struct dma_fence {
	const int *ops;
	u64 seqno;
	int status;
	struct dma_fence *parts[3];
};
struct dma_fence_unwrap { int i; };
#define dma_fence_unwrap_for_each(cur, it, f) \
	for ((it)->i = 0; ((cur) = (f)->parts[(it)->i]); (it)->i++)
#define dma_fence_is_signaled(f) ((f)->status != 0)
#define dma_fence_get_status(f) ((f)->status)
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define max(a, b) ((a) > (b) ? (a) : (b))
#define spin_lock(l) assert(!(*(l))++)
#define spin_unlock(l) assert((*(l))-- == 1)
#define spin_lock_irqsave(l, f) do { (f) = 1; spin_lock(l); } while (0)
#define spin_unlock_irqrestore(l, f) do { assert(f); spin_unlock(l); } while (0)
#define READ_ONCE(v) (v)
#define WRITE_ONCE(v, x) ((v) = (x))
#include "types.h"

struct pvg_kosm_ctx { u32 open_serial, epoch, queues; };
struct pvg_kosm {
	struct pvg_kosm_ctx *ctx[4];
	spinlock_t ctx_lock;
	bool display, show_wait, gone;
	u32 helper_epoch;
	struct kosm_kernel_block *kb;
	u64 show_refused, shows_refused, show_seq, shows_failed, shows, shows_wait;
};
struct pvg_device {
	struct pvg_kosm *kosm;
	struct { u64 undrawn; } frames;
};
struct pvg_surface {
	spinlock_t writer_lock;
	struct pvg_show_wait writer;
	u32 id, width, height, pitch, format;
};
static u64 sent;
#define kosm_helper_gone(k) ((k)->gone)
#define pvg_kms_frame_kicked(pvg) ((void)(pvg))
#define kosm_kring_put(k, r, bytes, end) (sent = 0, 0)
#define kosm_kring_put_for(k, epoch, r, bytes, end) \
	(assert((bytes) == sizeof(*(r))), sent = kosm_u64_get((r)->wait_commit_no), 0)
#include "wait.h"
#include "show.h"

/* The reservation may be busy even when the explicit fence has signaled. */
#define dma_resv_test_signaled(resv, usage) (!busy)
static void flip(struct pvg_device *pvg, struct pvg_surface *surface, struct dma_fence *fence,
		 bool busy, u64 expected_commit, bool replaced)
{
	struct { struct pvg_show_wait wait; } state = {}, *pstate = &state;
	u64 before = pvg->frames.undrawn, waits = pvg->kosm->shows_wait;

	assert(pvg_kosm_surface_wait(pvg, surface, fence, &state.wait) == replaced);
	assert(state.wait.commit_no == expected_commit);
	assert(!pvg->kosm->ctx_lock && !surface->writer_lock);
#include "count.h"
	assert(pvg->frames.undrawn == before + (busy && !replaced));
	assert(!pvg_kosm_display_show(pvg, surface, state.wait.commit_no ? &state.wait : NULL));
	assert(sent == expected_commit && pvg->kosm->shows_wait == waits + replaced);
}

int main(void)
{
	static struct kosm_kernel_block kb;
	struct pvg_kosm_ctx a = { 7, 3, 2 }, b = { 9, 3, 2 };
	struct pvg_kosm k = { .ctx = { &a, &b }, .display = true, .show_wait = true,
			      .helper_epoch = 3, .kb = &kb };
	struct pvg_device pvg = { .kosm = &k };
	struct pvg_surface s = { .id = 1 };
	struct pvg_show_wait writer = { .open_serial = 7, .epoch = 3, .commit_no = 12 };
	struct pvg_show_wait prepared;
	struct pvg_kosm_fence f = { .base = { .ops = &kosm_fence_ops, .seqno = 15 },
				    .ctx_index = 1, .open_serial = 9, .epoch = 3 };
	struct pvg_kosm_fence g = f;
	struct dma_fence group = { .parts = { &f.base, &g.base } };

	kosm_surface_set_writer(&s, &writer);
	writer.commit_no = 8;
	kosm_surface_set_writer(&s, &writer);
	flip(&pvg, &s, NULL, false, 12, false);
	assert(!pvg_kosm_surface_wait(&pvg, &s, NULL, &prepared) && prepared.commit_no == 12);
	a.open_serial++;
	assert(!pvg_kosm_display_show(&pvg, &s, &prepared) && !sent && !k.shows_wait);
	flip(&pvg, &s, NULL, true, 0, false);
	a.open_serial--;
	k.ctx[0] = NULL;
	flip(&pvg, &s, NULL, false, 0, false);
	k.ctx[0] = &a;

	/* A valid cached writer must never override an unusable in-fence. */
	f.base.ops = &foreign_ops;
	flip(&pvg, &s, &group, true, 0, false);
	f.base.ops = &kosm_fence_ops;
	g.queue = 1;
	flip(&pvg, &s, &group, true, 0, false);
	group.status = f.base.status = g.base.status = 1;
	flip(&pvg, &s, &group, false, 0, false);
	g.queue = 0;
	g.base.status = -EIO;
	flip(&pvg, &s, &group, false, 0, false);
	g.base.status = 1;
	k.ctx[1] = NULL;
	flip(&pvg, &s, &group, false, 0, false);
	k.ctx[1] = &b;

	flip(&pvg, &s, &group, true, 15, false);
	group.status = f.base.status = g.base.status = 0;
	g.base.seqno = 19;
	flip(&pvg, &s, &group, true, 19, true);
	flip(&pvg, &s, NULL, true, 19, false);
	k.helper_epoch++;
	flip(&pvg, &s, NULL, false, 0, false);
	assert(k.shows_wait == 1 && pvg.frames.undrawn == 5);
	puts("PASS K_SHOW producer selection, monotonic commits and fence accounting");
}
