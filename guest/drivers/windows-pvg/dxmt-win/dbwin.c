// SPDX-License-Identifier: MIT
//
// dbwin: the standard debug-output monitor. Programs' OutputDebugString
// text (Windows' Direct3D debug layer writes its messages this way) goes to
// whoever owns the DBWIN_BUFFER section: 4096 bytes, the writer's process
// id as a DWORD, then the text. The writer waits for DBWIN_BUFFER_READY,
// fills the section and sets DBWIN_DATA_READY; we read it and set
// DBWIN_BUFFER_READY again. One listener in the session namespace and,
// when we have the right (administrator), one in Global\ for services.
//
// Usage: dbwin OUT.txt [STOP_EVENT_NAME]
// Appends "seconds.milliseconds pid text" lines to OUT.txt until Ctrl-C or
// until the named event (default "ruxn_dbwin_stop") is set.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define BUFFER_BYTES 4096

struct listener {
	const char *prefix;	// "" or "Global\\"
	HANDLE section, buffer_ready, data_ready;
	const BYTE *view;
};

static FILE *out;
static CRITICAL_SECTION out_lock;
static HANDLE stop;
static LARGE_INTEGER start, frequency;

static HANDLE named_event(const char *prefix, const char *name)
{
	char full[128];

	snprintf(full, sizeof(full), "%s%s", prefix, name);
	return CreateEventA(NULL, FALSE, FALSE, full);
}

static BOOL open_listener(struct listener *l, const char *prefix)
{
	char name[128];

	memset(l, 0, sizeof(*l));
	l->prefix = prefix;
	l->buffer_ready = named_event(prefix, "DBWIN_BUFFER_READY");
	l->data_ready = named_event(prefix, "DBWIN_DATA_READY");
	snprintf(name, sizeof(name), "%sDBWIN_BUFFER", prefix);
	l->section = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, BUFFER_BYTES, name);
	if (!l->buffer_ready || !l->data_ready || !l->section)
		return FALSE;
	if (GetLastError() == ERROR_ALREADY_EXISTS)
		fprintf(stderr, "dbwin: %sDBWIN_BUFFER already exists: another monitor may be running\n", prefix);
	l->view = MapViewOfFile(l->section, FILE_MAP_READ, 0, 0, BUFFER_BYTES);
	return l->view != NULL;
}

static void write_line(DWORD pid, const char *text, const char *prefix)
{
	LARGE_INTEGER now;
	double seconds;
	size_t n = strnlen(text, BUFFER_BYTES - sizeof(DWORD));

	QueryPerformanceCounter(&now);
	seconds = (double)(now.QuadPart - start.QuadPart) / (double)frequency.QuadPart;
	while (n && (text[n - 1] == '\n' || text[n - 1] == '\r'))
		n--;
	EnterCriticalSection(&out_lock);
	fprintf(out, "%.3f %lu %s%.*s\n", seconds, (unsigned long)pid, prefix, (int)n, text);
	fflush(out);
	LeaveCriticalSection(&out_lock);
}

static DWORD WINAPI listen_thread(void *param)
{
	struct listener *l = param;
	HANDLE waits[2] = { l->data_ready, stop };

	SetEvent(l->buffer_ready);
	for (;;) {
		DWORD r = WaitForMultipleObjects(2, waits, FALSE, INFINITE);

		if (r != WAIT_OBJECT_0)
			break;
		write_line(*(const DWORD *)l->view, (const char *)l->view + sizeof(DWORD),
			   l->prefix[0] ? "[global] " : "");
		SetEvent(l->buffer_ready);
	}
	return 0;
}

static BOOL WINAPI on_ctrl(DWORD type)
{
	(void)type;
	SetEvent(stop);
	return TRUE;
}

int main(int argc, char **argv)
{
	struct listener session, global;
	HANDLE threads[2];
	DWORD count = 0;

	if (argc < 2) {
		fprintf(stderr, "usage: dbwin OUT.txt [STOP_EVENT_NAME]\n");
		return 2;
	}
	out = fopen(argv[1], "a");
	if (!out) {
		fprintf(stderr, "dbwin: cannot open %s\n", argv[1]);
		return 1;
	}
	InitializeCriticalSection(&out_lock);
	QueryPerformanceFrequency(&frequency);
	QueryPerformanceCounter(&start);
	stop = CreateEventA(NULL, TRUE, FALSE, argc > 2 ? argv[2] : "ruxn_dbwin_stop");
	SetConsoleCtrlHandler(on_ctrl, TRUE);
	if (open_listener(&session, ""))
		threads[count++] = CreateThread(NULL, 0, listen_thread, &session, 0, NULL);
	else
		fprintf(stderr, "dbwin: no session listener (error %lu)\n", GetLastError());
	if (open_listener(&global, "Global\\"))
		threads[count++] = CreateThread(NULL, 0, listen_thread, &global, 0, NULL);
	else
		fprintf(stderr, "dbwin: no Global\\ listener (error %lu; needs administrator)\n", GetLastError());
	if (!count)
		return 1;
	fprintf(stderr, "dbwin: listening (%lu), writing %s; stop with Ctrl-C or the event\n", count, argv[1]);
	WaitForMultipleObjects(count, threads, TRUE, INFINITE);
	fclose(out);
	return 0;
}
