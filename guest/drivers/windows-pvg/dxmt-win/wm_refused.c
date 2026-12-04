// SPDX-License-Identifier: MIT
//
// A command buffer the device refused, kept for the Mac to read.
//
// The device says only that it refused a submit, not which command (run
// rn8: dwm's eleven-segment command buffer, 0xC000009C, and nothing in the
// host's log). So the first few refused submits of a process are written to
// C:\ruxnlog\refused-PID-N.bin, when that folder exists, and refused.py on
// the Mac lists their segments and commands. With RUXN_KEEP_SUBMIT=N in a
// process's environment its Nth submitted command buffer is kept the same
// way, as submit-PID-N.bin (wm_commands.c), to read what a program sent.
//
// The file: "RXRF", the resource count, each resource's number and flags,
// the segment count, then each segment's length and bytes; all numbers 32
// bits, little-endian. Only our own wire bytes are in it.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

void wm_umd_line(const char *line);	// wm_internal.h

#include "winemetal.h"
#include "winemetal_pvg.h"

#define MOST_DUMPS 4
// Bytes of a kept command buffer on one log line, as hex.
#define LINE_BYTES 160

static unsigned dumps;

// The file's bytes, gathered first so that they can go to a file or, in a
// process that may not write one (Edge's sandboxed GPU process), to the
// log as "keptbin NAME OFFSET HEX" lines, which refused.py turns back into
// the file.
struct gather {
	UCHAR *bytes;
	size_t length, room;
	bool ok;
};

static void put(struct gather *g, const void *bytes, size_t length)
{
	if (!g->ok || g->length + length > g->room) {
		g->ok = false;
		return;
	}
	memcpy(g->bytes + g->length, bytes, length);
	g->length += length;
}

static void put32(struct gather *g, uint32_t value)
{
	put(g, &value, sizeof(value));
}

static void to_log(const char *name, const struct gather *g)
{
	static const char digits[] = "0123456789abcdef";
	char hex[2 * LINE_BYTES + 1];
	size_t at, i, n;

	for (at = 0; at < g->length; at += LINE_BYTES) {
		n = g->length - at < LINE_BYTES ? g->length - at : LINE_BYTES;
		for (i = 0; i < n; i++) {
			hex[2 * i] = digits[g->bytes[at + i] >> 4];
			hex[2 * i + 1] = digits[g->bytes[at + i] & 15];
		}
		hex[2 * n] = 0;
		pvg_log("keptbin %s %u %s", name, (unsigned)at, hex);
	}
}

// The file's bytes for one command buffer; g.ok false if they could not be had.
static struct gather gathered(const uint32_t *ids, const uint32_t *flags, unsigned resources,
			      const UCHAR *const *segments, const uint32_t *sizes, unsigned count)
{
	struct gather g;
	unsigned i;

	g.room = 12 + 8 * (size_t)resources;
	for (i = 0; i < count; i++)
		g.room += 4 + sizes[i];
	g.bytes = malloc(g.room);
	g.length = 0;
	g.ok = g.bytes != NULL;
	put(&g, "RXRF", 4);
	put32(&g, resources);
	for (i = 0; i < resources; i++) {
		put32(&g, ids[i]);
		put32(&g, flags[i]);
	}
	put32(&g, count);
	for (i = 0; i < count; i++) {
		put32(&g, sizes[i]);
		put(&g, segments[i], sizes[i]);
	}
	return g;
}

// The folder of the user-mode driver's log (RUXNUMD_LOG), which a run
// collects: a package build has no RUXN_LAB_LOG, and the hex lines below go
// to winemetal's own log, which inside a game goes to the kernel and no run
// collects (r144: a refusal and no refused-*.bin).
static bool keep_beside_driver_log(const char *name, const struct gather *g)
{
	WCHAR path[MAX_PATH], *slash;
	HANDLE file;
	DWORD n, written;
	bool ok;

	n = GetEnvironmentVariableW(L"RUXNUMD_LOG", path, MAX_PATH);
	if (!n || n >= MAX_PATH - 80)
		return false;
	slash = wcsrchr(path, L'\\');
	if (!slash)
		return false;
	swprintf(slash + 1, MAX_PATH - (size_t)(slash + 1 - path), L"%hs", name);
	file = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
	if (file == INVALID_HANDLE_VALUE)
		return false;
	ok = WriteFile(file, g->bytes, (DWORD)g->length, &written, NULL) && written == g->length;
	CloseHandle(file);
	return ok;
}

// To C:\ruxnlog\NAME (lab builds), beside the driver's log, or to the log as
// hex lines where no file can be written.
static bool keep(const char *name, struct gather *g)
{
	if (!g->ok)
		return false;
	if (keep_beside_driver_log(name, g))
		return true;
#ifdef RUXN_LAB_LOG
	{
		WCHAR path[MAX_PATH];
		HANDLE file = INVALID_HANDLE_VALUE;
		DWORD written;

		if (GetFileAttributesW(L"C:\\ruxnlog") != INVALID_FILE_ATTRIBUTES) {
			swprintf(path, MAX_PATH, L"C:\\ruxnlog\\%hs", name);
			file = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
		}
		if (file != INVALID_HANDLE_VALUE) {
			g->ok = WriteFile(file, g->bytes, (DWORD)g->length, &written, NULL) && written == g->length;
			CloseHandle(file);
			return g->ok;
		}
	}
#endif
	to_log(name, g);
	return g->ok;
}

// The last RECENT submits that went through, kept in memory while the lab
// log is on, and written out at the first refusal: a GPU fault is the
// device refusing a command buffer it had taken, and what came just
// before it may be what set it up (run rn75).
#define RECENT 6
static struct gather recent[RECENT];
static unsigned recent_next, recent_count;

void wm_recent_keep(const uint32_t *ids, const uint32_t *flags, unsigned resources,
		    const UCHAR *const *segments, const uint32_t *sizes, unsigned count)
{
	struct gather *slot = &recent[recent_next];

	if (!wm_lab_log_on() || dumps == MOST_DUMPS)
		return;
	free(slot->bytes);
	*slot = gathered(ids, flags, resources, segments, sizes, count);
	recent_next = (recent_next + 1) % RECENT;
	if (recent_count < RECENT)
		recent_count++;
}

static void recent_dump(void)
{
	char name[64];
	unsigned i, at;

	for (i = 0; i < recent_count; i++) {
		at = (recent_next + RECENT - recent_count + i) % RECENT;
		snprintf(name, sizeof(name), "recent-%lu-%u-%u.bin", GetCurrentProcessId(), dumps, i);
		pvg_log("%s: a command buffer that went through before the refusal, as %s",
			keep(name, &recent[at]) ? "kept" : "FAILED to keep", name);
		free(recent[at].bytes);
		recent[at].bytes = NULL;
	}
	recent_count = 0;
}

void wm_refused_dump(const char *what, const uint32_t *ids, const uint32_t *flags, unsigned resources,
		     const UCHAR *const *segments, const uint32_t *sizes, unsigned count)
{
	struct gather g;
	char name[64];
	bool ok;

	if (dumps == MOST_DUMPS)
		return;
	if (!strcmp(what, "refused"))
		recent_dump();
	g = gathered(ids, flags, resources, segments, sizes, count);
	snprintf(name, sizeof(name), "%s-%lu-%u.bin", what, GetCurrentProcessId(), dumps++);
	ok = keep(name, &g);
	free(g.bytes);
	pvg_log("%s: a command buffer, as %s", ok ? "kept" : "FAILED to keep", name);
	{
		char line[160];

		// Said in the driver's log too, which a run collects.
		snprintf(line, sizeof(line), "%s: a command buffer, as %s (beside the driver's log, or as keptbin lines in winemetal's log)",
			 ok ? "kept" : "not kept", name);
		wm_umd_line(line);
	}
}

static bool inflight_enabled(void)
{
	static int enabled = -1;

	if (enabled < 0) {
		char val[16];
		DWORD n = GetEnvironmentVariableA("RUXN_KEEP_LAST", val, sizeof(val));

		enabled = (n && n < sizeof(val) && strcmp(val, "0") != 0) ? 1 : 0;
	}
	return enabled == 1;
}

static HANDLE open_inflight_file(const char *prefix, const char *ext)
{
	WCHAR path[MAX_PATH], *slash;
	DWORD n;

	n = GetEnvironmentVariableW(L"RUXNUMD_LOG", path, MAX_PATH);
	if (n && n < MAX_PATH - 80 && (slash = wcsrchr(path, L'\\'))) {
		swprintf(slash + 1, MAX_PATH - (size_t)(slash + 1 - path), L"%hs-%lu.%hs",
			 prefix, GetCurrentProcessId(), ext);
	} else {
#ifdef RUXN_LAB_LOG
		swprintf(path, MAX_PATH, L"C:\\ruxnlog\\%hs-%lu.%hs", prefix, GetCurrentProcessId(), ext);
#else
		return INVALID_HANDLE_VALUE;
#endif
	}
	return CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
			   FILE_ATTRIBUTE_NORMAL, NULL);
}

static void overwrite_handle(HANDLE h, const void *bytes, size_t length)
{
	DWORD written = 0;

	if (h == INVALID_HANDLE_VALUE)
		return;
	SetFilePointer(h, 0, NULL, FILE_BEGIN);
	WriteFile(h, bytes, (DWORD)length, &written, NULL);
	SetEndOfFile(h);
}

static void write_inflight(const char *meta, size_t meta_len, const struct gather *g)
{
	static HANDLE cb_file = INVALID_HANDLE_VALUE;
	static HANDLE meta_file = INVALID_HANDLE_VALUE;

	if (cb_file == INVALID_HANDLE_VALUE)
		cb_file = open_inflight_file("inflight-cb", "bin");
	if (meta_file == INVALID_HANDLE_VALUE)
		meta_file = open_inflight_file("inflight-meta", "txt");
	if (g->ok)
		overwrite_handle(cb_file, g->bytes, g->length);
	overwrite_handle(meta_file, meta, meta_len);
}

void wm_inflight_cb(unsigned seq, const char *op, const uint32_t *ids, const uint32_t *flags,
		    unsigned resources, const UCHAR *const *segments, const uint32_t *sizes,
		    unsigned count)
{
	struct gather g;
	char meta[192];
	uint32_t total = 0;
	unsigned i;
	int n;

	if (!inflight_enabled())
		return;
	for (i = 0; i < count; i++)
		total += sizes[i];
	n = snprintf(meta, sizeof(meta), "seq=%u op=%s resources=%u segments=%u total_bytes=%u\r\n",
		     seq, op, resources, count, total);
	if (n < 0)
		n = 0;
	g = gathered(ids, flags, resources, segments, sizes, count);
	write_inflight(meta, (size_t)n, &g);
	free(g.bytes);
}

void wm_inflight_place(uint32_t number, int how, uint32_t base, const UCHAR *seg, uint32_t size)
{
	uint32_t id = (how == WM_PLACE_VIEW) ? base : number;
	uint32_t flags = 0;
	unsigned res_count = (how == WM_PLACE_SAMPLER) ? 0 : 1;
	struct gather g;
	char meta[192];
	int n;

	if (!inflight_enabled())
		return;
	n = snprintf(meta, sizeof(meta), "op=place obj=%u how=%d base=%u bytes=%u\r\n",
		     number, how, base, size);
	if (n < 0)
		n = 0;
	g = gathered(&id, &flags, res_count, &seg, &size, 1);
	write_inflight(meta, (size_t)n, &g);
	free(g.bytes);
}

// --- The submits in flight when the device stops answering -----------------
//
// A capture for one fault (2026-12-01: sixteen passes in a submit of a
// Direct3D 12 queue leave a GPU job that never ends). With
// RUXN_KEEP_STUCK=FOLDER the last STUCK_KEPT queued submits are kept in
// memory with their stamps, and when a wait for a stamp fails (the retire
// thread's, after ten seconds) they are written to FOLDER as
// stuck-PID-N-stampS.bin, in the format above, with stuck-PID-N.txt saying
// which stamp was waited for. Twice at most in a process.
#define STUCK_KEPT 8
#define STUCK_WRITES 2

static struct {
	struct gather g;
	uint64_t stamp;
} stuck_ring[STUCK_KEPT];
static unsigned stuck_next, stuck_written;
static char stuck_folder[MAX_PATH];

static bool stuck_enabled(void)
{
	static int on = -1;

	if (on < 0) {
		DWORD n = GetEnvironmentVariableA("RUXN_KEEP_STUCK", stuck_folder, sizeof(stuck_folder) - 80);

		on = n && n < sizeof(stuck_folder) - 80;
	}
	return on;
}

void wm_stuck_keep(uint64_t stamp, const uint32_t *ids, const uint32_t *flags, unsigned resources,
		   const UCHAR *const *segments, const uint32_t *sizes, unsigned count)
{
	unsigned slot = stuck_next++ % STUCK_KEPT;

	if (!stuck_enabled())
		return;
	free(stuck_ring[slot].g.bytes);
	stuck_ring[slot].g = gathered(ids, flags, resources, segments, sizes, count);
	stuck_ring[slot].stamp = stamp;
}

static void stuck_file(const char *name, const void *bytes, size_t length)
{
	char path[MAX_PATH + 96];
	HANDLE file;
	DWORD written;

	snprintf(path, sizeof(path), "%s\\%s", stuck_folder, name);
	file = CreateFileA(path, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
			   FILE_ATTRIBUTE_NORMAL | FILE_FLAG_WRITE_THROUGH, NULL);
	if (file == INVALID_HANDLE_VALUE)
		return;
	WriteFile(file, bytes, (DWORD)length, &written, NULL);
	CloseHandle(file);
}

void wm_stuck_write(uint64_t waited, unsigned long status, uint64_t last_submitted, unsigned in_flight)
{
	char name[96], text[1024];
	int n;
	unsigned i;

	if (!stuck_enabled() || stuck_written == STUCK_WRITES)
		return;
	n = snprintf(text, sizeof(text), "the wait for stamp %llu failed with status 0x%08lx; the last submit queued has "
		     "stamp %llu; %u in flight; kept:", (unsigned long long)waited, status,
		     (unsigned long long)last_submitted, in_flight);
	for (i = 0; i < STUCK_KEPT; i++) {
		if (!stuck_ring[i].g.bytes || !stuck_ring[i].g.ok)
			continue;
		snprintf(name, sizeof(name), "stuck-%lu-%u-stamp%llu.bin", GetCurrentProcessId(), stuck_written,
			 (unsigned long long)stuck_ring[i].stamp);
		stuck_file(name, stuck_ring[i].g.bytes, stuck_ring[i].g.length);
		if (n > 0 && (size_t)n < sizeof(text) - 32)
			n += snprintf(text + n, sizeof(text) - n, " %llu", (unsigned long long)stuck_ring[i].stamp);
	}
	snprintf(name, sizeof(name), "stuck-%lu-%u.txt", GetCurrentProcessId(), stuck_written);
	if (n > 0)
		stuck_file(name, text, (size_t)n);
	stuck_written++;
}
