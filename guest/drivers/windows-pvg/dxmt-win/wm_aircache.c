// SPDX-License-Identifier: MIT
//
// Bounded LRU eviction for the guest %LOCALAPPDATA%\ruxn\air-cache store.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "winemetal_pvg.h"

#define DEFAULT_MAX_MB  256u
#define PRUNE_CADENCE   64L
#define TOUCH_AGE_100NS 36000000000ULL

struct cache_entry {
	uint64_t mtime;
	uint64_t size;
	char name[MAX_PATH];
};

static volatile LONG stores_since_prune = PRUNE_CADENCE - 1;
static volatile LONG pruning_now;

static int cmp_entry_mtime(const void *a, const void *b)
{
	const struct cache_entry *ea = a;
	const struct cache_entry *eb = b;

	if (ea->mtime < eb->mtime)
		return -1;
	return ea->mtime > eb->mtime ? 1 : 0;
}

static uint64_t filetime_u64(FILETIME ft)
{
	return ((uint64_t)ft.dwHighDateTime << 32) | (uint64_t)ft.dwLowDateTime;
}

static bool read_max_bytes(uint64_t *bytes_out)
{
	char val[32];
	DWORD n = GetEnvironmentVariableA("RUXN_AIR_CACHE_MAX_MB", val, sizeof(val));
	unsigned long mb = DEFAULT_MAX_MB;

	if (n > 0 && n < sizeof(val)) {
		char *end = NULL;
		unsigned long parsed = strtoul(val, &end, 10);
		if (end != val && *end == 0) {
			if (parsed == 0)
				return false;
			mb = parsed;
		}
	}
	*bytes_out = (uint64_t)mb << 20;
	return true;
}

void wm_aircache_touch_handle_if_old(HANDLE open_f, const char *path)
{
	HANDLE f;
	FILETIME wt, now;

	if (!path || !path[0])
		return;
	if (open_f != INVALID_HANDLE_VALUE) {
		if (!GetFileTime(open_f, NULL, NULL, &wt))
			return;
		GetSystemTimeAsFileTime(&now);
		uint64_t wt_u = filetime_u64(wt);
		uint64_t now_u = filetime_u64(now);
		if (now_u <= wt_u || (now_u - wt_u) < TOUCH_AGE_100NS)
			return;
		f = CreateFileA(path, FILE_WRITE_ATTRIBUTES,
				FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
				NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
		if (f != INVALID_HANDLE_VALUE) {
			SetFileTime(f, NULL, NULL, &now);
			CloseHandle(f);
		}
		return;
	}
	f = CreateFileA(path, FILE_WRITE_ATTRIBUTES | FILE_READ_ATTRIBUTES,
			FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
			NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return;
	if (GetFileTime(f, NULL, NULL, &wt)) {
		GetSystemTimeAsFileTime(&now);
		uint64_t wt_u = filetime_u64(wt);
		uint64_t now_u = filetime_u64(now);
		if (now_u > wt_u && (now_u - wt_u) >= TOUCH_AGE_100NS)
			SetFileTime(f, NULL, NULL, &now);
	}
	CloseHandle(f);
}

void wm_aircache_touch_if_old(const char *path)
{
	wm_aircache_touch_handle_if_old(INVALID_HANDLE_VALUE, path);
}

void wm_aircache_note_store(const char *dir)
{
	uint64_t max_bytes = 0, total = 0, target;
	char pattern[MAX_PATH], path[MAX_PATH];
	WIN32_FIND_DATAA fd;
	HANDLE find;
	struct cache_entry *entries = NULL;
	size_t count = 0, cap = 0;
	unsigned deleted = 0;
	uint64_t before;

	if (!dir || !dir[0] || !read_max_bytes(&max_bytes))
		return;
	if (((unsigned long)InterlockedIncrement(&stores_since_prune) % (unsigned long)PRUNE_CADENCE) != 0)
		return;
	if (InterlockedCompareExchange(&pruning_now, 1, 0) != 0)
		return;

	snprintf(pattern, sizeof(pattern), "%s\\*.rx*", dir);
	find = FindFirstFileA(pattern, &fd);
	if (find == INVALID_HANDLE_VALUE)
		goto out;
	do {
		if (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)
			continue;
		size_t nlen = strlen(fd.cFileName);
		if (nlen < 5 || (strcmp(fd.cFileName + nlen - 5, ".rxac") != 0 &&
				 strcmp(fd.cFileName + nlen - 5, ".rxrf") != 0))
			continue;
		uint64_t sz = ((uint64_t)fd.nFileSizeHigh << 32) | (uint64_t)fd.nFileSizeLow;
		total += sz;
		if (count == cap) {
			size_t ncap = cap ? cap * 2 : 128;
			struct cache_entry *m = realloc(entries, ncap * sizeof(*m));
			if (!m)
				break;
			entries = m;
			cap = ncap;
		}
		entries[count].mtime = filetime_u64(fd.ftLastWriteTime);
		entries[count].size = sz;
		snprintf(entries[count].name, sizeof(entries[count].name), "%s", fd.cFileName);
		count++;
	} while (FindNextFileA(find, &fd));
	FindClose(find);

	if (total <= max_bytes || !count)
		goto out;

	before = total;
	target = (max_bytes * 3u) / 4u;
	qsort(entries, count, sizeof(*entries), cmp_entry_mtime);
	for (size_t i = 0; i < count && total > target; i++) {
		snprintf(path, sizeof(path), "%s\\%s", dir, entries[i].name);
		if (DeleteFileA(path)) {
			total = total >= entries[i].size ? total - entries[i].size : 0;
			deleted++;
		}
	}
	if (deleted)
		pvg_log("air cache: pruned %u files, %llu -> %llu bytes (cap %llu MiB)",
			deleted, (unsigned long long)before, (unsigned long long)total,
			(unsigned long long)(max_bytes >> 20));

out:
	free(entries);
	InterlockedExchange(&pruning_now, 0);
}
