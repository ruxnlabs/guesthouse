// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: one device object per distinct sampler or
// depth-stencil descriptor. DXMT makes up to six depth-stencil states for
// every graphics pipeline (d3d12_pipeline_graphics.cpp: the state and its
// read-only and stencil-less variants), and a sampler per descriptor slot,
// so a game's task held 18,931 depth-stencil states and 1,987 samplers out
// of its 32,768 object numbers (r143 census), almost all alike. Each
// distinct descriptor now has one task object, shared by every handle made
// for it and counted; its number goes back when the last handle goes.
// Under winemetal's lock.

#include "wm_internal.h"

#define STATE_SLOTS 8192	// a power of two, more than a task's distinct states

struct state_entry {
	uint64_t key;		// FNV-1a of the kind and the wire descriptor; 0: empty
	uint32_t number;	// the task object
	uint32_t handles;	// winemetal handles sharing it
	uint64_t resource_id;	// a sampler's placement
};

static struct state_entry entries[STATE_SLOTS];

static uint64_t key_of(unsigned kind, const void *descriptor, size_t size)
{
	const unsigned char *p = descriptor;
	uint64_t h = 0xcbf29ce484222325ull ^ kind;

	while (size--)
		h = (h ^ *p++) * 0x100000001b3ull;
	return h ? h : 1;
}

static struct state_entry *find(uint64_t key, bool *found)
{
	unsigned i = (unsigned)key & (STATE_SLOTS - 1), n;

	for (n = 0; n < STATE_SLOTS; n++, i = (i + 1) & (STATE_SLOTS - 1)) {
		if (entries[i].key == key) {
			*found = true;
			return &entries[i];
		}
		if (!entries[i].key) {
			*found = false;
			return &entries[i];
		}
	}
	return NULL;
}

// The task object already made for this descriptor (its number, and a
// sampler's resource id), counted for one more handle; 0 if there is none.
uint32_t wm_state_shared(unsigned kind, const void *descriptor, size_t size, uint64_t *resource_id)
{
	bool found;
	struct state_entry *e = find(key_of(kind, descriptor, size), &found);

	if (!e || !found)
		return 0;
	e->handles++;
	if (resource_id)
		*resource_id = e->resource_id;
	return e->number;
}

// A task object just made for this descriptor, to be shared from now on.
void wm_state_made(unsigned kind, const void *descriptor, size_t size, uint32_t number, uint64_t resource_id)
{
	bool found;
	uint64_t key = key_of(kind, descriptor, size);
	struct state_entry *e = find(key, &found);

	if (!e || found)
		return;		// table full: the object stays unshared
	e->key = key;
	e->number = number;
	e->handles = 1;
	e->resource_id = resource_id;
}

// A handle let go of its state object: true when it was the last (or the
// object was never shared), so the task object goes.
bool wm_state_release(uint32_t number)
{
	unsigned i;

	for (i = 0; i < STATE_SLOTS; i++) {
		struct state_entry *e = &entries[i];

		if (e->key && e->number == number) {
			if (--e->handles)
				return false;
			// Deleted slot: the entries after it in its run move up.
			{
				unsigned hole = i, j = (i + 1) & (STATE_SLOTS - 1);

				e->key = 0;
				while (entries[j].key) {
					unsigned home = (unsigned)entries[j].key & (STATE_SLOTS - 1);

					if (((j - home) & (STATE_SLOTS - 1)) >= ((j - hole) & (STATE_SLOTS - 1))) {
						entries[hole] = entries[j];
						entries[j].key = 0;
						hole = j;
					}
					j = (j + 1) & (STATE_SLOTS - 1);
				}
			}
			return true;
		}
	}
	return true;
}
