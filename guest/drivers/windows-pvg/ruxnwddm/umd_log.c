// SPDX-License-Identifier: MIT
//
// A log for ruxnumd.dll, for the lab only: when the process that loads the
// driver has RUXNUMD_LOG set to a file name, each step of the adapter and
// device appends a line there. umdtest sets it. Otherwise, if the lab's
// folder C:\ruxnlog exists (wddm.ps1 makes it), each process writes
// umd-PID.txt there, the compositor included.

#include "umd.h"

#define LOG_PATH_CHARS	260

static HANDLE log_file = INVALID_HANDLE_VALUE;
static BOOL log_tried;

static HANDLE open_log(void)
{
	WCHAR path[LOG_PATH_CHARS];

	if (log_tried)
		return log_file;
	log_tried = TRUE;
	if (!GetEnvironmentVariableW(L"RUXNUMD_LOG", path, LOG_PATH_CHARS)) {
#ifdef RUXN_LAB_LOG
		static const WCHAR digits[] = L"0123456789";
		static const WCHAR prefix[] = L"C:\\ruxnlog\\umd-";
		DWORD pid = GetCurrentProcessId(), n = 0, i;
		WCHAR number[12];

		for (i = 0; prefix[i]; i++)
			path[n++] = prefix[i];
		i = 0;
		do {
			number[i++] = digits[pid % 10];
			pid /= 10;
		} while (pid);
		while (i)
			path[n++] = number[--i];
		path[n++] = L'.';
		path[n++] = L't';
		path[n++] = L'x';
		path[n++] = L't';
		path[n] = 0;
		if (GetFileAttributesW(L"C:\\ruxnlog") == INVALID_FILE_ATTRIBUTES)
			return INVALID_HANDLE_VALUE;
#else
		return INVALID_HANDLE_VALUE;
#endif
	}
	log_file = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
			       OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
	return log_file;
}

// "what value" as text, the value in hexadecimal.
void umd_log(const char *what, ULONG64 value)
{
	static const char hex[] = "0123456789abcdef";
	char line[160];
	HANDLE f = open_log();
	DWORD n = 0, written;
	int shift;

	if (f == INVALID_HANDLE_VALUE)
		return;
	while (*what && n < sizeof(line) - 24)
		line[n++] = *what++;
	line[n++] = ' ';
	line[n++] = '0';
	line[n++] = 'x';
	for (shift = 60; shift >= 0; shift -= 4)
		line[n++] = hex[(value >> shift) & 0xf];
	line[n++] = '\r';
	line[n++] = '\n';
	WriteFile(f, line, n, &written, NULL);
}

// Lines already made (each ending in CR LF), written as they are: the
// frame trace's recorded calls (umd12_trace.c).
void umd_log_text(const char *text, UINT bytes)
{
	HANDLE f = open_log();
	DWORD written;

	if (f != INVALID_HANDLE_VALUE && text && bytes)
		WriteFile(f, text, bytes, &written, NULL);
}

// Whether a log file is open, so callers can skip work that only feeds it.
BOOL umd_log_on(void)
{
	return open_log() != INVALID_HANDLE_VALUE;
}

static void put_text(char *line, DWORD *n, DWORD cap, const char *text)
{
	while (text && *text && *n < cap)
		line[(*n)++] = *text++;
}

static void put_number(char *line, DWORD *n, DWORD cap, ULONG64 value, UINT base, UINT digits)
{
	static const char symbols[] = "0123456789abcdef";
	char reversed[24];
	UINT count = 0;

	do {
		reversed[count++] = symbols[value % base];
		value /= base;
	} while (value && count < sizeof(reversed));
	while (count < digits && count < sizeof(reversed))
		reversed[count++] = '0';
	while (count && *n < cap)
		line[(*n)++] = reversed[--count];
}

// Text made from a format with %s (text), %u (decimal), %d (signed
// decimal), %x (hexadecimal, 8 digits) and %X (hexadecimal, 16 digits),
// filled from args[1] on (see umd_logf and umd_sformat in umd.h), into
// `line`, cut at `cap` bytes; returns its length (not terminated).
UINT umd_format_args(char *line, UINT cap, const char *format, const ULONG64 *args)
{
	DWORD n = 0;
	UINT next = 1;

	for (; *format && n < cap; format++) {
		if (*format != '%' || !format[1]) {
			line[n++] = *format;
			continue;
		}
		switch (*++format) {
		case 's':
			put_text(line, &n, cap, (const char *)(ULONG_PTR)args[next++]);
			break;
		case 'u':
			put_number(line, &n, cap, args[next++], 10, 1);
			break;
		case 'd':
			if ((LONG64)args[next] < 0) {
				put_text(line, &n, cap, "-");
				put_number(line, &n, cap, (ULONG64)-(LONG64)args[next++], 10, 1);
			} else {
				put_number(line, &n, cap, args[next++], 10, 1);
			}
			break;
		case 'x':
			put_text(line, &n, cap, "0x");
			put_number(line, &n, cap, args[next++], 16, 8);
			break;
		case 'X':
			put_text(line, &n, cap, "0x");
			put_number(line, &n, cap, args[next++], 16, 16);
			break;
		default:
			line[n++] = *format;
			break;
		}
	}
	return n;
}

// Into `out` (size bytes), terminated; the length.
UINT umd_sformat_args(char *out, UINT size, const char *format, const ULONG64 *args)
{
	UINT n;

	if (!size)
		return 0;
	n = umd_format_args(out, size - 1, format, args);
	out[n] = 0;
	return n;
}

// A line of the log (lines longer than LOG_LINE_BYTES are cut).
#define LOG_LINE_BYTES	1536

void umd_log_args(const char *format, const ULONG64 *args)
{
	char line[LOG_LINE_BYTES];
	HANDLE f = open_log();
	DWORD n, written;

	if (f == INVALID_HANDLE_VALUE)
		return;
	n = umd_format_args(line, LOG_LINE_BYTES - 2, format, args);
	line[n++] = '\r';
	line[n++] = '\n';
	WriteFile(f, line, n, &written, NULL);
}

// A line from winemetal (refused commands, dropped state), written to this
// log too; winemetal finds this by name in ruxnumd.dll or ruxnumd32.dll.
__declspec(dllexport) void WINAPI RuxnUmdLogLine(const char *line)
{
	if (line && umd_log_on())
		umd_logf("winemetal: %s", UMD_S(line));
}

// The inner device's error lines (DXMT's log calls this for each): logged,
// and the last one kept for the FAIL line of the call that made it, which
// runs on the same thread. Not WINAPI: the name must stay undecorated in the
// 32-bit build, where DXMT finds it by name.
static SRWLOCK inner_error_lock = SRWLOCK_INIT;
static char inner_error[1024];
static DWORD inner_error_thread;
static ULONGLONG inner_error_time;	// GetTickCount64 when it came

__declspec(dllexport) void RuxnUmdInnerError(const char *line)
{
	UINT n = 0;

	if (!line)
		return;
	if (umd_log_on())
		umd_logf("dxmt: %s", UMD_S(line));
	AcquireSRWLockExclusive(&inner_error_lock);
	while (line[n] && n < sizeof(inner_error) - 1) {
		inner_error[n] = line[n];
		n++;
	}
	inner_error[n] = 0;
	inner_error_thread = GetCurrentThreadId();
	inner_error_time = GetTickCount64();
	ReleaseSRWLockExclusive(&inner_error_lock);
}

// Copies the last inner error line into `to` (empty if there is none) and
// forgets it: this thread's, or else one another thread logged in the last
// 5 seconds, marked so. DXMT builds pipelines on worker threads (r142: the
// errors came on them, so the FAIL line of the call found none of its own).
void umd_inner_error_take(char *to, UINT size)
{
	static const char other[] = "(on another thread) ";
	UINT n = 0, k = 0;

	if (!size)
		return;
	AcquireSRWLockExclusive(&inner_error_lock);
	if (inner_error[0] && (inner_error_thread == GetCurrentThreadId() ||
			       GetTickCount64() - inner_error_time < 5000)) {
		if (inner_error_thread != GetCurrentThreadId())
			while (other[k] && n < size - 1)
				to[n++] = other[k++];
		for (k = 0; inner_error[k] && n < size - 1; k++)
			to[n++] = inner_error[k];
		inner_error[0] = 0;
		inner_error_thread = 0;
	}
	ReleaseSRWLockExclusive(&inner_error_lock);
	to[n] = 0;
}
