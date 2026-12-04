// SPDX-License-Identifier: MIT
//
// Which programs winemetal puts on Kosmodrom: games by default, any program
// with RUXN_KOSM=1, and never dwm.exe unless RUXN_KOSM_DWM=1.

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

// A game: a program in a game store's library folder. Windows has no flag for
// it, so the folder is the sign: Steam, Epic, GOG and the Xbox app.
static bool is_game_process(const WCHAR *path)
{
	static const WCHAR *const libraries[] = {
		L"\\steamapps\\common\\",
		L"\\Epic Games\\",
		L"\\GOG Galaxy\\Games\\",
		L"\\GOG Games\\",
		L"\\XboxGames\\",
	};
	const WCHAR *p;
	size_t i;

	for (p = path; *p; p++) {
		for (i = 0; i < sizeof(libraries) / sizeof(libraries[0]); i++) {
			if (_wcsnicmp(p, libraries[i], wcslen(libraries[i])) == 0)
				return true;
		}
	}
	return false;
}

// Kosmodrom is on by default for games only. Everything else (the desktop
// compositor, the shell, browsers and launchers, whose windows the compositor
// composes) stays on PVG, so the compositor never waits on a Kosmodrom fence.
// RUXN_KOSM=1 puts any program but dwm.exe on Kosmodrom; RUXN_KOSM=0 keeps a
// game off it (checked by the caller).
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
	if (!is_game_process(path)) {
		pvg_log("kosm: not in a game library, on PVG (set RUXN_KOSM=1 to override)");
		return true;
	}
	return false;
}
