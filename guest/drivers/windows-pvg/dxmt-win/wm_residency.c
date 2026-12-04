// SPDX-License-Identifier: MIT
//
// winemetal over ruxnpvg: residency sets (MTLResidencySet) and attaching them
// to command queues for D3D12 bindless descriptor heaps.

#include "wm_internal.h"

static void add_one(struct object *rset, obj_handle_t alloc)
{
	unsigned i;
	obj_handle_t *more;

	if (!alloc || alloc >= object_count || objects[alloc].kind == K_FREE)
		return;
	for (i = 0; i < rset->u.residency.count; i++)
		if (rset->u.residency.items[i] == alloc)
			return;
	if (rset->u.residency.count == rset->u.residency.room) {
		unsigned room = rset->u.residency.room ? rset->u.residency.room * 2 : 64;

		more = realloc(rset->u.residency.items, room * sizeof(*more));
		if (!more)
			return;
		rset->u.residency.items = more;
		rset->u.residency.room = room;
	}
	rset->u.residency.items[rset->u.residency.count++] = alloc;
}

static void remove_one(struct object *rset, obj_handle_t alloc)
{
	unsigned i;

	for (i = 0; i < rset->u.residency.count; i++) {
		if (rset->u.residency.items[i] == alloc) {
			rset->u.residency.items[i] = rset->u.residency.items[--rset->u.residency.count];
			return;
		}
	}
}

void wm_residency_destroy(struct object *o)
{
	free(o->u.residency.items);
	o->u.residency.items = NULL;
	o->u.residency.count = o->u.residency.room = 0;
}

void wm_queue_destroy(struct object *o)
{
	free(o->u.queue.sets);
	o->u.queue.sets = NULL;
	o->u.queue.set_count = o->u.queue.set_room = 0;
}

obj_handle_t MTLDevice_newResidencySet(obj_handle_t dev, uint64_t init_capacity, obj_handle_t *err_out)
{
	obj_handle_t h = 0;

	CALLED();
	(void)dev;
	if (err_out)
		*err_out = 0;
	if (wm_kosm_on) {
		EnterCriticalSection(&lock);
		h = new_object(K_RESIDENCY_SET);
		LeaveCriticalSection(&lock);
		return h;
	}
	EnterCriticalSection(&lock);
	h = new_object(K_RESIDENCY_SET);
	if (h && init_capacity) {
		unsigned cap = init_capacity > 4096 ? 4096 : (unsigned)init_capacity;
		obj_handle_t *items = malloc(cap * sizeof(*items));

		if (items) {
			objects[h].u.residency.items = items;
			objects[h].u.residency.room = cap;
		}
	}
	LeaveCriticalSection(&lock);
	if (!h) {
		pvg_log("FAILED: newResidencySet");
		if (err_out) {
			EnterCriticalSection(&lock);
			set_error(err_out, "out of handles for residency set");
			LeaveCriticalSection(&lock);
		}
	}
	return h;
}

void MTLResidencySet_addAllocations(obj_handle_t residency_set, const obj_handle_t *allocations, uint64_t count)
{
	struct object *r;
	uint64_t i;

	CALLED();
	if (wm_kosm_on || !allocations || !count)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r) {
		for (i = 0; i < count; i++)
			add_one(r, allocations[i]);
		r->u.residency.dirty = true;
	}
	LeaveCriticalSection(&lock);
}

void MTLResidencySet_removeAllocations(obj_handle_t residency_set, const obj_handle_t *allocations, uint64_t count)
{
	struct object *r;
	uint64_t i;

	CALLED();
	if (wm_kosm_on || !allocations || !count)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r) {
		for (i = 0; i < count; i++)
			remove_one(r, allocations[i]);
		r->u.residency.dirty = true;
	}
	LeaveCriticalSection(&lock);
}

void MTLResidencySet_removeAllAllocations(obj_handle_t residency_set)
{
	struct object *r;

	CALLED();
	if (wm_kosm_on)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r) {
		r->u.residency.count = 0;
		r->u.residency.dirty = true;
	}
	LeaveCriticalSection(&lock);
}

void MTLResidencySet_commit(obj_handle_t residency_set)
{
	struct object *r;

	CALLED();
	if (wm_kosm_on)
		return;
	EnterCriticalSection(&lock);
	r = get(residency_set, K_RESIDENCY_SET);
	if (r)
		r->u.residency.dirty = false;
	LeaveCriticalSection(&lock);
}

void MTLCommandQueue_addResidencySet(obj_handle_t queue, obj_handle_t residency_set)
{
	struct object *q, *r;
	unsigned i;
	obj_handle_t *more;

	CALLED();
	if (wm_kosm_on)
		return;
	EnterCriticalSection(&lock);
	q = get(queue, K_QUEUE);
	r = get(residency_set, K_RESIDENCY_SET);
	if (q && r) {
		for (i = 0; i < q->u.queue.set_count; i++) {
			if (q->u.queue.sets[i] == residency_set) {
				LeaveCriticalSection(&lock);
				return;
			}
		}
		if (q->u.queue.set_count == q->u.queue.set_room) {
			unsigned room = q->u.queue.set_room ? q->u.queue.set_room * 2 : 8;

			more = realloc(q->u.queue.sets, room * sizeof(*more));
			if (more) {
				q->u.queue.sets = more;
				q->u.queue.set_room = room;
			}
		}
		if (q->u.queue.set_count < q->u.queue.set_room)
			q->u.queue.sets[q->u.queue.set_count++] = residency_set;
	}
	LeaveCriticalSection(&lock);
}

// --- What a pass declares -------------------------------------------------
//
// Direct3D 12 keeps one residency set for the whole device: every buffer,
// texture and heap it has, as its shaders may reach any of them through a
// descriptor heap. On Metal that set costs a pass nothing. The device has
// no residency set, so a pass names each resource (useResource) and its
// submit lists it. A game has thousands, and the device's time for a pass
// grows with the square of the names in it, so:
//
//   - a texture that shaders only read is declared by the first pass that
//     has it, and after that only while a command that wrote it (a copy
//     into it) is in a submit the device has not finished
//     (RUXN_RESIDENCY_EVERY_PASS=1 declares it in every pass, as before
//     0.3.156.0). Without the name a pass ran before the copy had ended
//     (0.3.157.0 and RUXN_RESIDENCY_TEXTURES=first on 0.3.158.0: GPU
//     stalls of 10 to 32 s);
//   - everything a pass may write is declared in every pass: buffers,
//     heaps, textures a shader can write or a pass can draw into, and a
//     texture a command of this submit wrote. The device orders a pass
//     after the passes before it only through what both declare: with the
//     buffers declared once a submit (0.3.156.0) a compute pass ran before
//     the pass that fills its buffers had ended, and never ended itself;
//   - no search through a list: a resource's entry in the submit's list
//     comes from the list's index (pvgx_use), and what is declared is kept
//     by entry.
//
// What a name and a place in the list are for, as far as the game showed
// on 2026-12-01 (the menu's text and the flythrough, drawn or black; each
// was a switch in 0.3.167.0 or 0.3.168.0 and is gone):
//
//   - a texture that shaders only read, left out of the list once a pass had
//     declared it: black, although the harness drew one texture that way;
//   - buffers, heaps and writable textures not declared, two buffers of our
//     own declared by every pass in their place to keep the order: black;
//   - buffers and heaps declared in every pass, a writable texture only by
//     its first pass and while a copy into it was unfinished: a stall of
//     19.6 s, a GPU recovery on the host, then black.
//
// So a pass's names do more than order it: fewer of them have to be the
// names of what the pass does not reach, which only the translator knows.
//
// RUXN_RESIDENCY_STATS=FILE writes what the passes declare into a file
// every 2,000 submits (wm_residency_say).
//
// The usage each of the submit's names (cb->names) is wanted with by the
// pass being begun, and whether the name is declared in every pass. Used
// under the winemetal lock only.
static uint8_t wanted[PVGX_MOST_RESOURCES], always[PVGX_MOST_RESOURCES];
// The set as the last pass saw it: names declared in every pass, and names
// of textures only read.
static unsigned set_always, set_read_only, set_buffers;
// The same of the last pass begun, for the line wm_residency_say() writes
// (the set_ counts are the last walk's, which may be a submit's).
static unsigned last_always, last_read_only, last_buffers;

static uint64_t residency_passes, residency_declared, residency_known, residency_dropped;
static uint64_t residency_exact_passes, residency_fallback_passes;
static unsigned residency_most, residency_set_most, residency_list_last, residency_list_most;

// Textures only read that a command of the submit being formed wrote: they
// get the submit's stamp when it has one, and are declared by every pass
// until the device has finished that submit.
static obj_handle_t *written_now;
static unsigned written_now_count, written_now_room;
static uint64_t retired_stamp;

static void note_written(obj_handle_t h)
{
	if (objects[h].u.texture.written_stamp == UINT64_MAX)
		return;
	if (written_now_count == written_now_room) {
		unsigned room = written_now_room ? written_now_room * 2 : 256;
		obj_handle_t *more = realloc(written_now, room * sizeof(*more));

		if (!more) {
			// Never given a stamp: declared in every pass from here on.
			objects[h].u.texture.written_stamp = UINT64_MAX;
			return;
		}
		written_now = more;
		written_now_room = room;
	}
	objects[h].u.texture.written_stamp = UINT64_MAX;
	written_now[written_now_count++] = h;
}

// The submit just queued has this stamp.
void wm_residency_submitted(uint64_t stamp)
{
	unsigned i;

	for (i = 0; i < written_now_count; i++) {
		obj_handle_t h = written_now[i];

		if (h < object_count && objects[h].kind == K_TEXTURE && objects[h].u.texture.written_stamp == UINT64_MAX)
			objects[h].u.texture.written_stamp = stamp;
	}
	written_now_count = 0;
}

// The device has finished the submit of this stamp, and all before it.
void wm_residency_retired(uint64_t stamp)
{
	retired_stamp = stamp;
}

// How many passes of a Direct3D 12 queue share a submit: 16 (as many
// command buffers as a submit takes), or RUXN_SUBMIT_PASSES=N. One pass a
// submit (0.3.156.0 to 0.3.185.0) was held to be needed after a GPU job that
// never ended (0.3.159.0 with 16, run e5); that was Unreal's Nanite culling
// keeping the GPU for seconds with a wait that gave its command memory away
// after ten (wm_commands.c, 0.3.172.0). With 16 the benchmark's flythrough
// ran whole with Nanite on (c1) and off (m1, m2), 1.6 times the passes a
// second.
unsigned wm_residency_passes_a_submit(void)
{
	static int passes = -1;

	if (passes < 0) {
		char value[8];
		DWORD n = GetEnvironmentVariableA("RUXN_SUBMIT_PASSES", value, sizeof(value));

		passes = n && n < sizeof(value) ? atoi(value) : MOST_SEGMENTS;
		if (passes < 1)
			passes = 1;
		if (passes > MOST_SEGMENTS)
			passes = MOST_SEGMENTS;
	}
	return (unsigned)passes;
}

// A name is declared once in a submit, by the first of its passes that has
// it, also the names of buffers, heaps and writable textures
// (RUXN_RESIDENCY_SUBMIT=every puts them into every pass). That holds for
// the render and blit passes that share a submit (wm_commands.c); a compute
// pass has a submit of its own and so declares everything itself. With
// compute passes sharing submits and declaring nothing, Unreal's Nanite
// culling left a GPU job that never ended (0.3.186.0 and 0.3.187.0, runs d2
// and d3, the second with two buffers of ours declared by every pass to keep
// the order): a compute pass needs the names of what it reaches itself.
static bool once_a_submit(void)
{
	static int on = -1;

	if (on < 0) {
		char value[8];

		on = !(GetEnvironmentVariableA("RUXN_RESIDENCY_SUBMIT", value, sizeof(value)) == 5 &&
		       !memcmp(value, "every", 5));
	}
	return on;
}

static bool every_pass(void)
{
	static int on = -1;

	if (on < 0) {
		char value[4];

		on = GetEnvironmentVariableA("RUXN_RESIDENCY_EVERY_PASS", value, sizeof(value)) == 1 &&
		     value[0] == '1';
	}
	return on;
}

static bool exact_on(void)
{
	static int on = -1;

	if (on < 0) {
		char value[4];

		on = !(GetEnvironmentVariableA("RUXN_EXACT_NAMES", value, sizeof(value)) == 1 &&
		       value[0] == '0');
	}
	return on;
}

// What residency costs the passes, for the "alive" line: the passes that
// had a set, the names they declared and the names they left to an earlier
// pass of their submit, the most in one pass and in one set, and the names
// left out because the submit's list was full.
void wm_residency_say(void)
{
	static char path[MAX_PATH];
	static int to_file = -1;
	char line[768];
	int length;

	if (!residency_passes)
		return;
	length = snprintf(line, sizeof(line),
			  "residency: %llu passes declared %llu names (at most %u in one) and left %llu to an earlier "
			  "pass of their submit; a set had at most %u; the last pass's: %u names for every pass (%u of "
			  "them buffers and heaps), %u of textures declared once; the last submit listed %u resources, "
			  "the longest list %u; %llu left out of a full list of %u; %llu exact / %llu fallback",
			  (unsigned long long)residency_passes, (unsigned long long)residency_declared, residency_most,
			  (unsigned long long)residency_known, residency_set_most, last_always, last_buffers,
			  last_read_only, residency_list_last, residency_list_most,
			  (unsigned long long)residency_dropped, PVGX_MOST_RESOURCES,
			  (unsigned long long)residency_exact_passes,
			  (unsigned long long)residency_fallback_passes);
	pvg_log("%s", line);
	// RUXN_RESIDENCY_STATS=FILE: the line into a file of its own too, for a
	// run with no log (a log slows the game).
	if (to_file < 0)
		to_file = GetEnvironmentVariableA("RUXN_RESIDENCY_STATS", path, sizeof(path)) - 1 < sizeof(path) - 1;
	if (to_file && length > 0) {
		HANDLE file = CreateFileA(path, FILE_APPEND_DATA, FILE_SHARE_READ, NULL, OPEN_ALWAYS,
					  FILE_ATTRIBUTE_NORMAL, NULL);
		DWORD written;

		if (file != INVALID_HANDLE_VALUE) {
			WriteFile(file, line, (DWORD)length, &written, NULL);
			WriteFile(file, "\r\n", 2, &written, NULL);
			CloseHandle(file);
		}
	}
}

// A full list or a full table of names leaves the resource out; it does
// not fail the submit.
static bool full(const struct pvgx_resources *table, uint32_t id)
{
	if (table->count < PVGX_MOST_RESOURCES || pvgx_find(table, id) != PVGX_NOT_LISTED)
		return false;
	if (!residency_dropped++)
		pvg_log("residency: more than %u resources in one submit, the rest left out (first time)",
			PVGX_MOST_RESOURCES);
	return true;
}

// A resource of the set goes into the submit's list. A pass adds it with
// no flag, so that the written flag in the list stays what the submit's
// commands wrote; the submit itself marks every one written (list_flags).
static uint32_t list_flags;
static bool declaring;	// the walk is a pass's, not a submit's

static void list(struct command_buffer *cb, uint32_t id)
{
	if (id && !full(&cb->resources, id))
		pvgx_use(&cb->resources, id, list_flags);
}

// Whether a command of the submit so far wrote the resource (a copy into
// it, a pass drawing into it).
static bool written_here(const struct command_buffer *cb, uint32_t id)
{
	uint32_t entry = id ? pvgx_find(&cb->resources, id) : PVGX_NOT_LISTED;

	return entry != PVGX_NOT_LISTED && (cb->resources.flags[entry] & PVGX_RESOURCE_WRITTEN);
}

// A name of the set, wanted by this pass with this usage, in every pass or
// once a submit. A view has a name and no place in the list (the driver
// refuses a list with a view).
static void name(struct command_buffer *cb, uint32_t id, uint32_t usage, bool every)
{
	uint32_t entry;

	if (!id || !usage || full(&cb->names, id))
		return;
	entry = pvgx_use(&cb->names, id, 0);
	if (!wanted[entry]) {
		if (every)
			set_always++;
		else
			set_read_only++;
	}
	wanted[entry] |= (uint8_t)usage;
	always[entry] |= every;
}

static void want_allocation(struct command_buffer *cb, obj_handle_t h)
{
	struct object *o;
	unsigned i, was;

	if (!h || h >= object_count || objects[h].kind == K_FREE)
		return;
	o = &objects[h];
	switch (o->kind) {
	case K_BUFFER:
		list(cb, o->u.buffer.number);
		was = set_always;
		name(cb, o->u.buffer.number, WMTResourceUsageRead | WMTResourceUsageWrite, true);
		set_buffers += set_always - was;
		break;
	case K_TEXTURE: {
		uint32_t tu = o->u.texture.info.usage;
		uint32_t usage = ((tu & WMTTextureUsageShaderRead) ? WMTResourceUsageRead : 0) |
				 ((tu & WMTTextureUsageShaderWrite) ? WMTResourceUsageWrite : 0);
		uint32_t base = o->u.texture.listed ? o->u.texture.listed : o->u.texture.number;
		bool writable = tu & (WMTTextureUsageShaderWrite | WMTTextureUsageRenderTarget |
				      WMTTextureUsageShaderAtomic);
		bool here = written_here(cb, base) || written_here(cb, o->u.texture.stencil_number);
		bool every, pending;

		// The submit's own walk comes after its last command: what it
		// finds written waits for the submit's stamp.
		if (here && !writable && !declaring)
			note_written(h);
		pending = here || o->u.texture.written_stamp > retired_stamp;
		every = writable || pending || residency_exact_passes > 0;

		// Listed whatever its usage (left out of the list a texture
		// reads as black); named only where a shader can reach it.
		list(cb, base);
		list(cb, o->u.texture.stencil_number);
		if (!every && !every_pass()) {
			if (o->u.texture.named_once)
				break;
			if (declaring && usage)
				o->u.texture.named_once = true;
		}
		name(cb, base, usage, every);
		name(cb, o->u.texture.view_number, usage, every);
		if (o->u.texture.listed && o->u.texture.number != o->u.texture.listed)
			name(cb, o->u.texture.number, usage, every);
		name(cb, o->u.texture.stencil_number, usage, every);
		break;
	}
	case K_HEAP:
		list(cb, o->u.heap.number);
		was = set_always;
		name(cb, o->u.heap.number, WMTResourceUsageRead | WMTResourceUsageWrite, true);
		set_buffers += set_always - was;
		for (i = 0; i < o->u.heap.child_count; i++)
			want_allocation(cb, o->u.heap.children[i]);
		break;
	default:
		break;
	}
}

// Every resource of the queue's sets into the submit's list and names,
// wanted[] filled with the usage of each name. False when the queue has no
// set.
static bool want_sets(struct command_buffer *cb, uint32_t flags)
{
	struct object *q;
	unsigned i, j;

	if (!cb || !cb->queue)
		return false;
	q = get(cb->queue, K_QUEUE);
	if (!q || !q->u.queue.set_count)
		return false;
	memset(wanted, 0, sizeof(wanted));
	memset(always, 0, sizeof(always));
	set_always = set_read_only = set_buffers = 0;
	list_flags = flags;
	declaring = !flags;
	for (i = 0; i < q->u.queue.set_count; i++) {
		struct object *r = get(q->u.queue.sets[i], K_RESIDENCY_SET);

		if (!r)
			continue;
		if (r->u.residency.count > residency_set_most)
			residency_set_most = r->u.residency.count;
		for (j = 0; j < r->u.residency.count; j++)
			want_allocation(cb, r->u.residency.items[j]);
	}
	return true;
}

// The submit's list gets every resource of the queue's sets, each marked
// as written.
void wm_residency_apply(struct command_buffer *cb)
{
	if (!exact_on() || cb->needs_global_residency) {
		if (!want_sets(cb, PVGX_RESOURCE_WRITTEN))
			return;
	}
	residency_list_last = cb->resources.count;
	if (residency_list_last > residency_list_most)
		residency_list_most = residency_list_last;
}

// The usage to declare a name with in this pass, or 0: what the pass wants
// that no earlier pass of the submit declared. What was declared before
// (kept as the name's flags) is declared again with it, so a name's usage
// only grows.
static uint32_t to_declare(struct command_buffer *cb, uint32_t entry)
{
	uint32_t usage = wanted[entry];

	if (!usage)
		return 0;
	if ((!always[entry] || once_a_submit()) && !every_pass() && !(usage & ~cb->names.flags[entry])) {
		residency_known++;
		return 0;
	}
	usage |= cb->names.flags[entry];
	cb->names.flags[entry] = usage;
	return usage;
}

static void count_pass(unsigned names)
{
	last_always = set_always;
	last_read_only = set_read_only;
	last_buffers = set_buffers;
	residency_passes++;
	residency_declared += names;
	if (names > residency_most)
		residency_most = names;
}

static void wm_residency_encode_compute(struct command_buffer *cb, struct pvgx_encoder *enc)
{
	unsigned names = 0;
	uint32_t entry;

	if (!want_sets(cb, 0))
		return;
	for (entry = 0; entry < cb->names.count; entry++) {
		uint32_t usage = to_declare(cb, entry);

		if (!usage)
			continue;
		pvg_wire_compute_use_resource(enc->wire, cb->names.ids[entry], usage);
		names++;
	}
	count_pass(names);
}

static void wm_residency_encode_render(struct command_buffer *cb, struct pvgx_encoder *enc)
{
	// A render pass's names go out in batches of one usage.
	static const uint32_t usage_groups[3] = {
		WMTResourceUsageRead,
		WMTResourceUsageWrite,
		WMTResourceUsageRead | WMTResourceUsageWrite,
	};
	static uint8_t declare[PVGX_MOST_RESOURCES];	// under the winemetal lock
	uint32_t batch[32];
	unsigned names = 0, g;
	uint32_t entry, n;

	if (!want_sets(cb, 0))
		return;
	for (entry = 0; entry < cb->names.count; entry++)
		declare[entry] = (uint8_t)to_declare(cb, entry);
	for (g = 0; g < ARRAYSIZE(usage_groups); g++) {
		n = 0;
		for (entry = 0; entry < cb->names.count; entry++) {
			if (declare[entry] != usage_groups[g])
				continue;
			batch[n++] = cb->names.ids[entry];
			if (n == ARRAYSIZE(batch)) {
				pvg_wire_use_resources(enc->wire, batch, n, usage_groups[g],
						       WMTRenderStageVertex | WMTRenderStageFragment);
				names += n;
				n = 0;
			}
		}
		if (n) {
			pvg_wire_use_resources(enc->wire, batch, n, usage_groups[g],
					       WMTRenderStageVertex | WMTRenderStageFragment);
			names += n;
		}
	}
	count_pass(names);
}

void wm_residency_encode_pass(struct command_buffer *cb, struct encoder *e,
			      const struct wmtcmd_base *cmd_head)
{
	struct object *q;

	if (!e || e->residency_done)
		return;
	if (cmd_head && !cmd_head->next.ptr) {
		if (e->kind == E_RENDER && (cmd_head->type == WMTRenderCommandWaitForFence ||
					    cmd_head->type == WMTRenderCommandUpdateFence))
			return;
		if (e->kind == E_COMPUTE && (cmd_head->type == WMTComputeCommandWaitForFence ||
					     cmd_head->type == WMTComputeCommandUpdateFence))
			return;
	}
	q = cb && cb->queue ? get(cb->queue, K_QUEUE) : NULL;
	if (!q || !q->u.queue.set_count)
		return;
	e->residency_done = true;
	if (exact_on() && cmd_head && cmd_head->reserved[0] == 0x5245u) {
		const struct wmtcmd_base *c;
		unsigned names = 0;

		for (c = (const struct wmtcmd_base *)cmd_head->next.ptr; c && c->reserved[0] == 0x5245u;
		     c = (const struct wmtcmd_base *)c->next.ptr) {
			if ((e->kind == E_RENDER && c->type == WMTRenderCommandUseResource) ||
			    (e->kind == E_COMPUTE && c->type == WMTComputeCommandUseResource))
				names++;
		}
		residency_exact_passes++;
		residency_passes++;
		residency_declared += names;
		if (names > residency_most)
			residency_most = names;
		return;
	}
	cb->needs_global_residency = true;
	residency_fallback_passes++;
	if (e->kind == E_RENDER)
		wm_residency_encode_render(cb, &e->x);
	else
		wm_residency_encode_compute(cb, &e->x);
}

#define LIST_WITHOUT_SETS 2048	// a submit of a queue with no residency set goes at this many

// Whether the next pass must begin a new submit. A queue with residency
// sets (Direct3D 12) packs render and blit passes, as many as
// wm_residency_passes_a_submit() says (16 unless told), while the list has
// room for a pass's own resources; a compute pass goes in a submit of its
// own. Unreal's Nanite culling (compute passes that feed each other through
// queues in memory) left a GPU job of over 40 s when it shared a submit
// with other passes (0.3.188.0, run d4, and e5 before it); alone it ends.
// Without sets (Direct3D 11) half a list of resources goes, as ever.
// RUXN_COMPUTE_ALONE=0: a compute pass shares a submit as render and blit
// passes do, and so declares a name once in it. A switch for trying it: with
// Nanite's culling this was a GPU job that never ended (runs d2, d3), before
// its store 4 GiB past a buffer was cured in 0.3.195.0.
static bool compute_alone(void)
{
	static int alone = -1;

	if (alone < 0) {
		char value[4];

		alone = !(GetEnvironmentVariableA("RUXN_COMPUTE_ALONE", value, sizeof(value)) == 1 && value[0] == '0');
	}
	return alone;
}

bool wm_submit_is_full(const struct command_buffer *cb, int next)
{
	const struct object *q = get(cb->queue, K_QUEUE);

	if (cb->segments == MOST_SEGMENTS)
		return true;
	if (q && q->u.queue.set_count)
		return cb->segments && ((compute_alone() && (next == E_COMPUTE || cb->last_kind == E_COMPUTE)) ||
					cb->segments >= wm_residency_passes_a_submit() ||
					cb->resources.count > PVGX_MOST_RESOURCES - 1024);
	return cb->resources.count > LIST_WITHOUT_SETS;
}

void wm_say_before_sending(const struct command_buffer *cb)
{
	static unsigned sending;
	char ids[96];
	uint32_t hash = 2166136261u;
	unsigned i, n = 0;
	size_t j;

	for (i = 0; i < cb->resources.count && i < 8 && n < sizeof(ids) - 12; i++)
		n += (unsigned)snprintf(ids + n, sizeof(ids) - n, "%u%s ", cb->resources.ids[i],
					cb->resources.flags[i] ? "w" : "");
	ids[n] = 0;
	for (i = 0; i < cb->segments; i++) {
		const UCHAR *at = cb->memory.chunk->user + cb->segment_offset[i];

		for (j = 0; j < cb->segment_size[i]; j++)
			hash = (hash ^ at[j]) * 16777619u;
	}
	pvg_log("sending %u: %u resources (%s), %u segments, first %llu bytes, fnv %08x", ++sending,
		cb->resources.count, ids, cb->segments, (unsigned long long)cb->segment_size[0], hash);
}

void wm_say_listed_non_resources(const struct command_buffer *cb)
{
	unsigned i, said = 0;

	for (i = 0; i < cb->resources.count && said < 8; i++) {
		const char *what = wm_census_not_resource(cb->resources.ids[i]);

		if (what) {
			pvg_log("FAILED: the refused command buffer lists object %u (entry %u of %u), which is %s",
				cb->resources.ids[i], i, cb->resources.count, what);
			said++;
		}
	}
	if (!said)
		pvg_log("FAILED: the refused command buffer lists %u objects, every one a live buffer or texture as "
			"winemetal counts them; its %u segments are %llu bytes from offset %llu", cb->resources.count,
			cb->segments, (unsigned long long)cb->segment_size[0], (unsigned long long)cb->segment_offset[0]);
}
