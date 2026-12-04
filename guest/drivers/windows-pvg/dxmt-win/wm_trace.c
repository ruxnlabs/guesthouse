// SPDX-License-Identifier: MIT
//
// winemetal's part of the user-mode driver's frame trace
// (RUXNUMD_TRACE_FRAME, ruxnwddm's umd12_trace.c): while the driver says a
// frame is traced (RuxnTraceFrame(1)), every command winemetal drops or
// changes, every encoder it refuses and every FAILED line go to the
// driver's log each time, not only the first time of the run, with where
// in the command buffer they happened. The driver submits the traced
// frame's lists one at a time, so these lines follow the list they belong
// to. At most MOST_LINES lines a traced frame.

#include "wm_internal.h"

#define MOST_LINES 4000

static volatile LONG tracing, lines;
// Where the command being encoded is, set by the encoders (wm_commands.c).
static _Thread_local char place[160];

__declspec(dllexport) void __cdecl RuxnTraceFrame(unsigned on)
{
	InterlockedExchange(&lines, 0);
	InterlockedExchange(&tracing, on != 0);
}

bool wm_tracing(void)
{
	return tracing != 0;
}

void wm_trace_place(const char *where)
{
	snprintf(place, sizeof(place), "%s", where ? where : "");
}

void wm_trace_say(const char *kind, const char *what)
{
	char line[400];
	LONG n;

	if (!tracing)
		return;
	n = InterlockedIncrement(&lines);
	if (n > MOST_LINES) {
		if (n == MOST_LINES + 1)
			wm_umd_line("trace: no more winemetal lines for this frame");
		return;
	}
	snprintf(line, sizeof(line), "trace: %s: %s%s%s%s", kind, what, place[0] ? " [" : "", place,
		 place[0] ? "]" : "");
	wm_umd_line(line);
}
