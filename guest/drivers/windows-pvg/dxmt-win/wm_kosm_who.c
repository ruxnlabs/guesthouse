// SPDX-License-Identifier: MIT
//
// Which programs winemetal puts on Kosmodrom: all user applications and games
// by default, except Windows system/shell UI processes unless RUXN_KOSM=1,
// and never dwm.exe unless RUXN_KOSM_DWM=1.

#include "wm_internal.h"
#include "wm_kosm.h"

bool wm_kosm_env_is(const char *name, char ch)
{
	char v[8];
	DWORD n = GetEnvironmentVariableA(name, v, sizeof(v));

	return n == 1 && v[0] == ch;
}

static bool is_system_ui_process(const WCHAR *path)
{
	WCHAR sysroot[MAX_PATH];
	DWORD s = GetEnvironmentVariableW(L"SystemRoot", sysroot, MAX_PATH - 1);
	const WCHAR *p;

	if (s && s < MAX_PATH - 1) {
		if (sysroot[s - 1] != L'\\') {
			sysroot[s++] = L'\\';
			sysroot[s] = 0;
		}
		if (_wcsnicmp(path, sysroot, s) == 0)
			return true;
	}
	for (p = path; *p; p++) {
		if (_wcsnicmp(p, L"\\WindowsApps\\", 13) == 0)
			return true;
	}
	return false;
}

// Kosmodrom is on by default for all non-system programs (games, benchmarks,
// browsers, tools). The desktop compositor (dwm.exe) and Windows shell/inbox
// UI stay on PVG by default. RUXN_KOSM=1 puts any program except dwm.exe on
// Kosmodrom; RUXN_KOSM=0 keeps any program off it (checked by the caller).
bool wm_kosm_process_skipped(void)
{
	WCHAR path[MAX_PATH], *base;
	DWORD n = GetModuleFileNameW(NULL, path, MAX_PATH);

	if (!n || n >= MAX_PATH)
		return false;
	base = wcsrchr(path, L'\\');
	base = base ? base + 1 : path;
	if (_wcsicmp(base, L"dwm.exe") == 0 && !wm_kosm_env_is("RUXN_KOSM_DWM", '1')) {
		pvg_log("kosm: skipping dwm.exe (set RUXN_KOSM_DWM=1 to override)");
		return true;
	}
	if (wm_kosm_env_is("RUXN_KOSM", '1'))
		return false;
	if (is_system_ui_process(path)) {
		pvg_log("kosm: skipping Windows shell process (set RUXN_KOSM=1 to override)");
		return true;
	}
	return false;
}
