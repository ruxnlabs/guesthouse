// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// What a child ring remembers of refused commands, as the Linux driver's
// pvg_child.c does with its jobs.
//
// The device names a refused command by its place, a byte position in the
// ring, not by its stamp. So every command keeps its start, length and stamp
// in a table until the device has stamped it, and a refused place is turned
// into the stamp of the command whose bytes lie there. The table has a slot
// for each stamp modulo RUXNWDDM_CHILD_JOBS; ring_child.c lets no command in
// whose slot still holds one in flight, so nothing is allocated when a
// command is queued.
//
// A refused stamp is kept for waits that come later, through the WAIT ioctl
// or never. The newest RUXNWDDM_CHILD_REFUSALS are kept; see
// ruxnwddm_child_refusal_note() for what happens past that.
//
// Everything here runs under the ring's lock, at PASSIVE_LEVEL. The
// interrupt routine touches none of it.

#include "ruxnwddm.h"

void ruxnwddm_child_refusals_reset(RUXNWDDM_CHILD_RING *c)
{
	RtlZeroMemory(c->jobs, sizeof(c->jobs));
	RtlZeroMemory(c->refusals, sizeof(c->refusals));
	c->refusal_count = 0;
	c->doubt_from = 0;
	c->doubt_to = 0;
	c->resumed_at = RUXNWDDM_CHILD_NO_FAULT;
	c->resumed_stamp = 0;
}

void ruxnwddm_child_job_add(RUXNWDDM_CHILD_RING *c, ULONG64 stamp, ULONG start, ULONG length)
{
	RUXNWDDM_CHILD_JOB *job = &c->jobs[stamp % RUXNWDDM_CHILD_JOBS];

	job->stamp = stamp;
	job->start = start;
	job->length = length;
	// Last, so an interrupt that reads it finds the rest in place.
	InterlockedExchange64(&job->queued_at, KeQueryPerformanceCounter(NULL).QuadPart);
}

// The stamp of the command in flight whose bytes lie at the place AT, or 0
// if none does. In flight is every stamp past COMPLETED. The oldest match
// wins, as in the Linux driver: once the device has read past a command its
// bytes may be written over by a newer one while the older is unstamped.
ULONG64 ruxnwddm_child_job_at(const RUXNWDDM_CHILD_RING *c, ULONG at, ULONG64 completed)
{
	ULONG64 last = (ULONG64)c->last_stamp;
	ULONG64 stamp;

	if (last > completed + RUXNWDDM_CHILD_JOBS)
		completed = last - RUXNWDDM_CHILD_JOBS;
	for (stamp = completed + 1; stamp <= last; stamp++) {
		const RUXNWDDM_CHILD_JOB *job = &c->jobs[stamp % RUXNWDDM_CHILD_JOBS];

		// Stamps skip the ones whose low word is 0, so a slot may hold
		// an older stamp than the one looked for.
		if (job->stamp != stamp)
			continue;
		// The place may be a running counter or one within the ring;
		// the ring's size divides 2^32, so either wraps the same way.
		if ((ULONG)(at - job->start) % RUXNWDDM_CHILD_BYTES < job->length)
			return stamp;
	}
	return 0;
}

static void child_doubt(RUXNWDDM_CHILD_RING *c, ULONG64 from, ULONG64 to)
{
	if (from > to)
		return;
	if (!c->doubt_to) {
		c->doubt_from = from;
		c->doubt_to = to;
		return;
	}
	if (from < c->doubt_from)
		c->doubt_from = from;
	if (to > c->doubt_to)
		c->doubt_to = to;
}

// Notes a refusal of STAMP, or of an unknown command if STAMP is 0, with
// COMPLETED the last stamp done before it.
//
// A refused command must never be reported done, so what cannot be told
// apart is taken as refused. A refusal at a place where no command in flight
// lies may be any command in flight then, so all of them are in doubt. When
// more than RUXNWDDM_CHILD_REFUSALS are noted, the oldest is dropped and put
// in doubt too. The doubt is one range of stamps, widened as needed: a wait
// for a stamp in it reports a refusal even if its command was done. That
// takes a ring that has refused many commands or refused one the driver
// never queued, whose task is failing already.
void ruxnwddm_child_refusal_note(RUXNWDDM_CHILD_RING *c, ULONG64 stamp, ULONG64 completed)
{
	ULONG slot;

	if (!stamp) {
		child_doubt(c, completed + 1, (ULONG64)c->last_stamp);
		return;
	}
	slot = (ULONG)(c->refusal_count % RUXNWDDM_CHILD_REFUSALS);
	if (c->refusal_count >= RUXNWDDM_CHILD_REFUSALS)
		child_doubt(c, c->refusals[slot], c->refusals[slot]);
	c->refusals[slot] = stamp;
	c->refusal_count++;
}

BOOLEAN ruxnwddm_child_refused(const RUXNWDDM_CHILD_RING *c, ULONG64 stamp)
{
	ULONG i;

	// Unused entries are 0, and no stamp waited for is.
	for (i = 0; i < RUXNWDDM_CHILD_REFUSALS; i++) {
		if (c->refusals[i] == stamp)
			return TRUE;
	}
	return c->doubt_to && stamp >= c->doubt_from && stamp <= c->doubt_to;
}
