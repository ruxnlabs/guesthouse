// SPDX-License-Identifier: MIT
//
// thrprof PID SECONDS OUT.txt [TID]
//
// Where one thread of another process spends its CPU time: the instrument
// for "which layer of ours is slow" inside a game. It picks the thread that
// used the most CPU over half a second (or takes TID), then every 2 ms stops
// it, reads its program counter and the frame chain, and lets it go. Each
// sample is written as one line of "module+offset" frames, leaf first, for
// a symbol table on the build machine to name. Code with no module is the
// x64 emulator's translation of the program's own code.
//
// Reads only. It needs no symbols and no debugger in the guest.

#include <windows.h>
#include <psapi.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MOST_MODULES	512
#define MOST_FRAMES	40
#define SAMPLE_MS	2
#define PICK_MS		500

struct module {
	ULONG64 base, size;
	char name[64];
};

static struct module modules[MOST_MODULES];
static unsigned module_count;

static void read_modules(HANDLE process)
{
	HMODULE handles[MOST_MODULES];
	DWORD bytes = 0;
	unsigned i;

	if (!EnumProcessModulesEx(process, handles, sizeof(handles), &bytes, LIST_MODULES_ALL))
		return;
	module_count = bytes / sizeof(handles[0]);
	if (module_count > MOST_MODULES)
		module_count = MOST_MODULES;
	for (i = 0; i < module_count; i++) {
		MODULEINFO info = { 0 };

		GetModuleInformation(process, handles[i], &info, sizeof(info));
		modules[i].base = (ULONG64)(ULONG_PTR)info.lpBaseOfDll;
		modules[i].size = info.SizeOfImage;
		if (!GetModuleBaseNameA(process, handles[i], modules[i].name, sizeof(modules[i].name)))
			strcpy(modules[i].name, "?");
	}
}

static void put_address(FILE *out, ULONG64 address)
{
	unsigned i;

	for (i = 0; i < module_count; i++) {
		if (address >= modules[i].base && address - modules[i].base < modules[i].size) {
			fprintf(out, "%s+%llx", modules[i].name, address - modules[i].base);
			return;
		}
	}
	fprintf(out, "none+%llx", address);
}

static ULONG64 cpu_100ns(HANDLE thread)
{
	FILETIME made, ended, kernel, user;

	if (!GetThreadTimes(thread, &made, &ended, &kernel, &user))
		return 0;
	return (((ULONG64)kernel.dwHighDateTime << 32) | kernel.dwLowDateTime) +
	       (((ULONG64)user.dwHighDateTime << 32) | user.dwLowDateTime);
}

// The thread of the process that used the most CPU over PICK_MS.
static DWORD busiest_thread(DWORD pid)
{
	static DWORD ids[4096];
	static ULONG64 before[4096];
	HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
	THREADENTRY32 entry = { .dwSize = sizeof(entry) };
	unsigned count = 0, i;
	ULONG64 most = 0;
	DWORD best = 0;

	if (snap == INVALID_HANDLE_VALUE)
		return 0;
	if (Thread32First(snap, &entry)) {
		do {
			if (entry.th32OwnerProcessID == pid && count < 4096)
				ids[count++] = entry.th32ThreadID;
		} while (Thread32Next(snap, &entry));
	}
	CloseHandle(snap);
	for (i = 0; i < count; i++) {
		HANDLE thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, FALSE, ids[i]);

		before[i] = thread ? cpu_100ns(thread) : 0;
		if (thread)
			CloseHandle(thread);
	}
	Sleep(PICK_MS);
	for (i = 0; i < count; i++) {
		HANDLE thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, FALSE, ids[i]);
		ULONG64 used;

		if (!thread)
			continue;
		used = cpu_100ns(thread) - before[i];
		CloseHandle(thread);
		if (used > most) {
			most = used;
			best = ids[i];
		}
	}
	printf("busiest thread %lu: %llu ms of %u\n", best, most / 10000, PICK_MS);
	return best;
}

// One sample: the program counter, the link register, then the frame chain.
static void sample(HANDLE process, HANDLE thread, FILE *out)
{
	CONTEXT context;
	ULONG64 frame, pair[2];
	SIZE_T got;
	unsigned depth;

	context.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
	if (SuspendThread(thread) == (DWORD)-1)
		return;
	if (!GetThreadContext(thread, &context)) {
		ResumeThread(thread);
		return;
	}
	put_address(out, context.Pc);
	fputc(' ', out);
	put_address(out, context.Lr);
	frame = context.Fp;
	for (depth = 0; depth < MOST_FRAMES && frame && !(frame & 7); depth++) {
		if (!ReadProcessMemory(process, (void *)(ULONG_PTR)frame, pair, sizeof(pair), &got) ||
		    got != sizeof(pair))
			break;
		fputc(' ', out);
		put_address(out, pair[1]);
		if (pair[0] <= frame)
			break;
		frame = pair[0];
	}
	ResumeThread(thread);
	fputc('\n', out);
}

int main(int argc, char **argv)
{
	DWORD pid, tid, end;
	HANDLE process, thread;
	FILE *out;
	unsigned samples = 0, i;

	if (argc < 4) {
		fprintf(stderr, "usage: thrprof PID SECONDS OUT.txt [TID]\n");
		return 2;
	}
	pid = strtoul(argv[1], NULL, 10);
	process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, FALSE, pid);
	if (!process) {
		fprintf(stderr, "the process could not be opened: %lu\n", GetLastError());
		return 1;
	}
	tid = argc > 4 ? strtoul(argv[4], NULL, 10) : busiest_thread(pid);
	thread = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, FALSE, tid);
	if (!thread) {
		fprintf(stderr, "the thread could not be opened: %lu\n", GetLastError());
		return 1;
	}
	out = fopen(argv[3], "w");
	if (!out) {
		fprintf(stderr, "the output file could not be made\n");
		return 1;
	}
	read_modules(process);
	for (i = 0; i < module_count; i++)
		fprintf(out, "module %s %llx %llx\n", modules[i].name, modules[i].base, modules[i].size);
	end = GetTickCount() + strtoul(argv[2], NULL, 10) * 1000;
	while ((LONG)(end - GetTickCount()) > 0) {
		sample(process, thread, out);
		samples++;
		Sleep(SAMPLE_MS);
	}
	fclose(out);
	printf("thread %lu: %u samples\n", tid, samples);
	return 0;
}
