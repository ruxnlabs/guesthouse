// SPDX-License-Identifier: MIT
// Has the GPU stopped finishing this process's commits? Pure logic, shared by
// wm_kosm.c and tests/stall_test.c.
//
// macOS ends an endless compute job neither with an error nor after a time,
// so the driver has to notice by itself. The clock runs for the oldest
// unfinished commit, and only while the GPU may be working on it:
//  - not before the Mac has encoded it. It may still build a pipeline, which
//    can take minutes;
//  - not for the waits in front of it, for another program or the CPU. The
//    guest does not see when such a wait ends, but Metal lets go of each after
//    4 s and runs what is behind it (measured), so each adds a little more.
//
// A second clock is for the Mac's helper. One that is gone shows in the
// context's state, but one that hangs does not, and every wait here would last
// for ever. It runs while the helper has work of this process, gets no further
// in the ring, and no commit ends: it may build pipelines out of turn, and
// then runs commits while the oldest pipeline waits.
//
// Both count only time in which somebody looked, so neither a machine that
// slept nor a paused virtual machine makes them run out.

#ifndef WM_KOSM_STALL_H
#define WM_KOSM_STALL_H

#include <stdbool.h>
#include <stdint.h>

#define WM_STALL_LIMIT_MS	10000u
#define WM_STALL_WAIT_MS	5000u	// for each wait in front of a commit
// A longer pause between two looks means that the machine slept.
#define WM_STALL_LOOK_MS	2000u
// Far above the longest pipeline builds seen, of about two minutes.
#define WM_HELPER_LIMIT_MS	600000u

// What is known of the latest commits, by number. With more than this in
// flight the oldest one's place holds a later one, which only makes the clock
// start later.
#define WM_COMMITS		512u

struct wm_commits {
	uint64_t ends[WM_COMMITS];	// in the ring, or all ones until it is written
	uint32_t waits[WM_COMMITS];	// before it, since the last commit
};

// Before the number is given out: writing the commit may itself have to wait
// for the ring, and the clock is looked at there.
static inline void wm_commit_begin(struct wm_commits *c, uint64_t no, uint32_t waits)
{
	__atomic_store_n(&c->ends[no % WM_COMMITS], UINT64_MAX, __ATOMIC_RELEASE);
	__atomic_store_n(&c->waits[no % WM_COMMITS], waits, __ATOMIC_RELEASE);
}

static inline void wm_commit_written(struct wm_commits *c, uint64_t no, uint64_t end)
{
	__atomic_store_n(&c->ends[no % WM_COMMITS], end, __ATOMIC_RELEASE);
}

static inline uint64_t wm_awake_ms(uint64_t looked_ms, uint64_t now_ms)
{
	uint64_t gap = now_ms - looked_ms;

	return !looked_ms || gap > WM_STALL_LOOK_MS ? 0 : gap;
}

struct wm_stall {
	bool waiting, held, behind;
	uint64_t looked_ms, completed, consumed;
	uint64_t idle_ms, behind_ms;
};

enum wm_stall_answer { WM_STALL_NONE, WM_STALL_GPU, WM_STALL_HELPER };

// One look at the queue. ring_head: how far the ring is written, consumed: how
// far the Mac has encoded it. Anything but NONE: give up.
static inline enum wm_stall_answer wm_stall_look(struct wm_stall *s, uint64_t now_ms, uint64_t completed,
						 uint64_t last_commit, uint64_t consumed, uint64_t ring_head,
						 const struct wm_commits *c, uint32_t limit_ms)
{
	uint64_t gap = wm_awake_ms(s->looked_ms, now_ms);
	bool moved = !s->waiting || completed != s->completed;
	uint64_t end = __atomic_load_n(&c->ends[(completed + 1) % WM_COMMITS], __ATOMIC_ACQUIRE);
	uint32_t waits = __atomic_load_n(&c->waits[(completed + 1) % WM_COMMITS], __ATOMIC_ACQUIRE);

	s->looked_ms = now_ms;
	s->behind_ms = s->behind && consumed == s->consumed && completed == s->completed ? s->behind_ms + gap : 0;
	s->behind = consumed < ring_head;
	s->consumed = consumed;
	if (s->behind && s->behind_ms >= WM_HELPER_LIMIT_MS)
		return WM_STALL_HELPER;

	s->waiting = completed < last_commit;
	if (!s->waiting || moved || consumed < end) {
		s->completed = completed;
		s->idle_ms = 0;
		s->held = s->waiting && consumed < end;
		return WM_STALL_NONE;
	}
	if (s->held) {	// encoded since the last look, so only now on the GPU
		s->held = false;
		return WM_STALL_NONE;
	}
	s->idle_ms += gap;
	return s->idle_ms >= limit_ms + (uint64_t)waits * WM_STALL_WAIT_MS ? WM_STALL_GPU : WM_STALL_NONE;
}

// The wait for one answer of the Mac. It is due once the Mac has read the
// request, and then comes at once: a short limit finds a request that is lost.
// Before that the Mac may be busy with what was asked earlier, for as long as
// the helper may take.
struct wm_reply {
	uint64_t looked_ms, due_ms, busy_ms;
};

static inline bool wm_reply_late(struct wm_reply *r, uint64_t now_ms, bool due, uint32_t limit_ms)
{
	uint64_t gap = wm_awake_ms(r->looked_ms, now_ms);

	r->looked_ms = now_ms;
	*(due ? &r->due_ms : &r->busy_ms) += gap;
	return r->due_ms >= limit_ms || r->busy_ms >= WM_HELPER_LIMIT_MS;
}

#endif
