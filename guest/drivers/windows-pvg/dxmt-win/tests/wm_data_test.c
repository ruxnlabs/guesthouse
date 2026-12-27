// SPDX-License-Identifier: MIT
//
// Run beside the DLL under test. Exercise the exported dispatch-data
// lifetime without creating a Metal device or requiring a GPU.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <psapi.h>
#include <stdint.h>
#include <stdio.h>

typedef uint64_t (*create_fn)(uint64_t, uint64_t);
typedef void (*ref_fn)(uint64_t);

static SIZE_T private_bytes(void)
{
	PROCESS_MEMORY_COUNTERS_EX stats = {0};

	if (!GetProcessMemoryInfo(GetCurrentProcess(), (PROCESS_MEMORY_COUNTERS *)&stats, sizeof(stats)))
		return 0;
	return stats.PrivateUsage;
}

int main(void)
{
#ifdef _WIN64
	const WCHAR *library = L"winemetal.dll";
#else
	const WCHAR *library = L"winemetal32.dll";
#endif
	HMODULE dll = LoadLibraryExW(library, NULL, LOAD_LIBRARY_SEARCH_APPLICATION_DIR);
	static const unsigned char bytes[8192] = {1};
	SIZE_T start = 0, end;

	if (!dll) {
		fprintf(stderr, "Cannot load local winemetal (error %lu)\n", GetLastError());
		return 1;
	}
	create_fn create = (create_fn)GetProcAddress(dll, "DispatchData_alloc_init");
	ref_fn retain = (ref_fn)GetProcAddress(dll, "NSObject_retain");
	ref_fn release = (ref_fn)GetProcAddress(dll, "NSObject_release");
	if (!create || !retain || !release)
		return 1;

	for (unsigned i = 0; i < 128 + 4096; ++i) {
		if (i == 128)
			start = private_bytes();
		uint64_t h = create((uintptr_t)bytes, sizeof(bytes));
		if (!h)
			return 1;
		retain(h);
		release(h);
		uint64_t empty = create(0, 0);
		if (!empty || h == empty)
			return 1;
		release(empty);
		release(h);
	}
	end = private_bytes();
	if (!start || !end)
		return 1;
	printf("4096 released copies of 8192 bytes, private bytes %zu -> %zu\n", (size_t)start, (size_t)end);
	// The unfixed path retains 32 MiB. Allow for heap growth and logging.
	return end > start + 8 * 1024 * 1024;
}
