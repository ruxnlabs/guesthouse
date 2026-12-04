// SPDX-License-Identifier: MIT
//
// The frame trace's window and the frame's sets (see umd12_trace.h).
//
// RUXNUMD_TRACE_FRAME=N: the window for the frame that ends at present F
// (F = N, 2N, ...) opens at present F - 1; command lists reset from then on
// are recorded. At each ExecuteCommandLists in the window the lists' calls
// are written to the log, then each list is submitted and drained on its
// own, so that what winemetal says of it (its trace lines) follows it. At
// present F the frame's targets and textures are read back by a command
// list of the driver's own, run on the present's queue there and then
// (umd12_trace_read.c); the window closes when the present's list has run,
// or at the next present if the runtime never runs it (a present that adds
// no GPU work). A list reset before the window opened and executed in it is
// named, its calls not shown.
//
// The frame's sets (resources drawn, copied into or sampled, pipelines
// drawn with) are merged from each list as it is executed; the frame
// statistics use them too.

#include "umd12_trace_internal.h"

#define FRAME_TARGETS	256
#define FRAME_PIPELINES	128

BOOL umd12_trace_on;
volatile LONG umd12_trace_window;
static LONG trace_every;
static volatile LONG presents;
static BOOL closing, open_next;
static LONG closing_frame;
static UINT lists_seen, lists_unseen;
static CRITICAL_SECTION frame_lock;
static UMD12_TR_TARGET frame_targets[FRAME_TARGETS];
static UINT frame_target_count;
static UMD12_TR_DRAWN frame_drawn[FRAME_PIPELINES];
static UINT frame_drawn_count;
static volatile LONG rotations_said;

void umd12_tr_winemetal(BOOL on)
{
	static void(__cdecl *trace)(unsigned);
	static BOOL looked;

	if (!looked) {
		HMODULE wm = GetModuleHandleA("winemetal.dll");

		if (!wm)
			wm = GetModuleHandleA("winemetal32.dll");
		if (wm)
			trace = (void(__cdecl *)(unsigned))(void *)GetProcAddress(wm, "RuxnTraceFrame");
		looked = trace != NULL;
	}
	if (trace)
		trace(on ? 1 : 0);
}

static void open_window(LONG frame)
{
	lists_seen = lists_unseen = 0;
	umd12_trace_window = frame;
	umd_logf("umd12 trace frame %u begins: command lists reset from now on are recorded", (ULONG64)frame);
	umd12_tr_winemetal(TRUE);
}

static void close_window(const char *how)
{
	LONG frame = umd12_trace_window;

	umd12_tr_winemetal(FALSE);
	umd_logf("umd12 trace frame %u ends (%s): %u lists executed, %u of them reset before the trace began",
		 (ULONG64)frame, UMD_S(how), (ULONG64)lists_seen, (ULONG64)lists_unseen);
	umd12_trace_window = 0;
	closing = FALSE;
	if (open_next) {
		open_next = FALSE;
		open_window(closing_frame + 1);
	}
}

void umd12_trace_init(void)
{
	static volatile LONG once;
	char value[16];
	LONG n = 0;
	UINT i;

	if (InterlockedExchange(&once, 1))
		return;
	InitializeCriticalSection(&frame_lock);
	umd12_views_init();
	if (!umd12_trace_on)
		return;
	umd_zero(value, sizeof(value));
	GetEnvironmentVariableA("RUXNUMD_TRACE_FRAME", value, sizeof(value) - 1);
	for (i = 0; i < 9 && value[i] >= '0' && value[i] <= '9'; i++)
		n = n * 10 + (value[i] - '0');
	trace_every = n;
	if (n <= 0) {
		umd12_trace_on = FALSE;
		return;
	}
	umd_logf("umd12 trace: the frame ending at present %u, and every %u presents after it", (ULONG64)n,
		 (ULONG64)n);
	if (n == 1)
		open_window(1);
}

// A list's sets into the frame's; under frame_lock.
static void merge(const struct umd12_tr_list *t)
{
	UINT i, k;

	for (i = 0; i < t->target_count; i++) {
		const UMD12_TR_TARGET *from = &t->targets[i];
		UMD12_TR_TARGET *to = umd12_tr_target_add(frame_targets, &frame_target_count, FRAME_TARGETS, from->r,
							  from->inner, from->why);

		if (to)
			to->draws += from->draws;
	}
	for (i = 0; i < t->drawn_count; i++) {
		for (k = 0; k < frame_drawn_count; k++)
			if (frame_drawn[k].pso == t->drawn[i].pso)
				break;
		if (k == frame_drawn_count && frame_drawn_count < FRAME_PIPELINES)
			frame_drawn[frame_drawn_count++] = t->drawn[i];
	}
}

// Before the lists run (from q_execute12): their sets merged; in the
// traced frame each list written, submitted and drained on its own (TRUE:
// the lists have been executed here).
BOOL umd12_tr_execute(UMD12_COMMAND_QUEUE *q, UINT count, UMD12_COMMAND_LIST *const *lists)
{
	static volatile LONG executes;
	LONG frame = umd12_trace_window, execute;
	BOOL presented = FALSE;
	UINT i;

	EnterCriticalSection(&frame_lock);
	for (i = 0; i < count; i++)
		if (lists[i] && lists[i]->trace)
			merge(lists[i]->trace);
	LeaveCriticalSection(&frame_lock);
	if (!umd12_trace_on || !frame || !q || !q->inner)
		return FALSE;
	execute = InterlockedIncrement(&executes);
	for (i = 0; i < count; i++) {
		UMD12_COMMAND_LIST *cl = lists[i];
		const struct umd12_tr_list *t = cl ? cl->trace : NULL;
		ID3D12CommandList *inner;

		if (!cl || !cl->inner)
			continue;
		lists_seen++;
		umd_logf("umd12 trace frame %u: queue %X execute %u, list %u of %u: cl %X type %u, %u calls recorded",
			 (ULONG64)frame, (ULONG64)(ULONG_PTR)q, (ULONG64)execute, (ULONG64)i + 1, (ULONG64)count,
			 (ULONG64)(ULONG_PTR)cl, (ULONG64)cl->type, (ULONG64)(t && t->window == frame ? t->calls : 0));
		if (t && t->window == frame) {
			umd_log_text(t->text, t->used);
			if (t->overflow)
				umd_logf("    (the record stopped growing at %u bytes)", (ULONG64)t->used);
		} else {
			lists_unseen++;
			umd_logf("    (reset before the trace began: its calls are not shown)");
		}
		presented |= t && t->has_present;
		inner = (ID3D12CommandList *)cl->inner;
		ID3D12CommandQueue_ExecuteCommandLists(q->inner, 1, &inner);
		umd12_queue_drain(q);
		umd_logf("umd12 trace frame %u: list %u of execute %u done (queue drained)", (ULONG64)frame,
			 (ULONG64)i + 1, (ULONG64)execute);
	}
	if (closing && presented)
		close_window("its present list has run");
	return TRUE;
}

// A resource going: out of the frame's sets, which would otherwise read it.
void umd12_tr_resource_gone(UMD12_RESOURCE *r)
{
	UINT i;

	if (!umd12_views_on || !r)
		return;
	EnterCriticalSection(&frame_lock);
	for (i = 0; i < frame_target_count;) {
		if (frame_targets[i].r == r || frame_targets[i].inner == r->inner)
			frame_targets[i] = frame_targets[--frame_target_count];
		else
			i++;
	}
	for (i = 0; i < frame_drawn_count; i++) {
		UMD12_TR_DRAWN *d = &frame_drawn[i];
		UINT k;

		for (k = 0; k < d->textures;) {
			if (d->texture[k].r == r || d->texture[k].inner == r->inner)
				d->texture[k] = d->texture[--d->textures];
			else
				k++;
		}
	}
	LeaveCriticalSection(&frame_lock);
}

// The statistics' line: draws aimed at what is presented, and the resource
// drawn into most. Under frame_lock.
static void say_targets(LONG frame, const UMD12_RESOURCE *src)
{
	const UMD12_TR_TARGET *most = NULL;
	UINT i, by_inner = 0, by_resource = 0, drawn = 0, copied = 0;

	for (i = 0; i < frame_target_count; i++) {
		const UMD12_TR_TARGET *t = &frame_targets[i];

		drawn += (t->why & TR_DRAWN) != 0;
		copied += (t->why & TR_COPIED) != 0;
		if (src && t->inner == src->inner)
			by_inner += t->draws;
		if (src && t->r == src)
			by_resource += t->draws;
		if (!t->depth && (!most || t->draws > most->draws))
			most = t;
	}
	umd_logf("umd12 frame %u targets: %u draws into the presented resource's inner (res %X inner %X), %u into "
		 "views of its driver resource; %u resources drawn into, %u copied into",
		 (ULONG64)frame, (ULONG64)by_inner, (ULONG64)(ULONG_PTR)src, (ULONG64)(ULONG_PTR)(src ? src->inner : NULL),
		 (ULONG64)by_resource, (ULONG64)drawn, (ULONG64)copied);
	if (most)
		umd_logf("umd12 frame %u most drawn into: res %X inner %X %u x %u fmt %u samples %u, %u draws%s",
			 (ULONG64)frame, (ULONG64)(ULONG_PTR)most->r, (ULONG64)(ULONG_PTR)most->inner, (ULONG64)most->width,
			 (ULONG64)most->height, (ULONG64)most->format, (ULONG64)most->samples, (ULONG64)most->draws,
			 UMD_S(most->why & TR_COPIED ? ", also copied into" : ""));
}

// At each present, before the present's copy is recorded (from
// umd12_cl_present).
void umd12_tr_present(UMD12_COMMAND_LIST *cl, UMD12_COMMAND_QUEUE *q, UMD12_RESOURCE *src, UMD12_RESOURCE *dst, LONG frame,
		      BOOL say_stats)
{
	BOOL traced = FALSE;
	LONG p;

	if (!umd12_views_on)
		return;
	p = InterlockedIncrement(&presents);
	EnterCriticalSection(&frame_lock);
	if (umd12_trace_on) {
		umd12_tr_read_finish();
		if (closing)
			close_window("its present list never ran here");
		if (umd12_trace_window == p) {
			umd12_tr_present_line(cl, src, dst);
			if (src && src->inner)
				umd12_tr_target_add(frame_targets, &frame_target_count, FRAME_TARGETS, src, src->inner,
						    TR_PRESENTED);
			say_targets(p, src);
			traced = TRUE;
			umd12_tr_read_record(cl ? cl->dev : NULL, q, p, frame_targets, frame_target_count, frame_drawn, frame_drawn_count);
			closing = TRUE;
			closing_frame = p;
			open_next = (p + 1) % trace_every == 0;
		} else if (!umd12_trace_window && (p + 1) % trace_every == 0) {
			open_window(p + 1);
		}
	}
	if (say_stats && umd12_stats_on && !traced)
		say_targets(frame, src);
	frame_target_count = 0;
	frame_drawn_count = 0;
	LeaveCriticalSection(&frame_lock);
}

// DXGI traded the swap chain buffers' inner resources (umd12_present.c):
// said the first times and while a frame is traced.
void umd12_tr_rotated(UINT count, void *const *resources)
{
	UINT i;

	if (!umd_log_on() || (InterlockedIncrement(&rotations_said) > 4 && !umd12_trace_window))
		return;
	umd_logf("umd12 rotate identities of %u buffers (inner resources now, in order):", (ULONG64)count);
	for (i = 0; i < count && i < 8; i++) {
		const UMD12_RESOURCE *r = resources[i];

		umd_logf("umd12   [%u] res %X inner %X", (ULONG64)i, (ULONG64)(ULONG_PTR)r,
			 (ULONG64)(ULONG_PTR)(r ? r->inner : NULL));
	}
}
