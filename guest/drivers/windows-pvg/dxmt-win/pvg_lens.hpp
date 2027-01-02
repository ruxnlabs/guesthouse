// SPDX-License-Identifier: MIT
// DXMT imports winemetal. Older copies simply have no Lens entry point.
#pragma once
#ifdef _WIN32
#include <windows.h>
namespace dxmt {
// Same values as umd_lens.h. The optional export takes a plain C unsigned.
enum { LensLeftOut = 1, LensUnsupported = 6, LensDxmtError = 7 };
inline void
LensFault(unsigned kind, const void *site, const char *detail) {
  using Tell = void(__cdecl *)(unsigned, const void *, const char *);
  static auto tell = []() -> Tell {
#ifdef _WIN64
    auto dll = GetModuleHandleA("winemetal.dll");
#else
    auto dll = GetModuleHandleA("winemetal32.dll");
#endif
    return dll ? reinterpret_cast<Tell>(reinterpret_cast<void *>(GetProcAddress(dll, "RuxnLensFault"))) : nullptr;
  }();
  if (tell)
    tell(kind, site, detail);
}
}
#define PVG_LENS(kind, text) do { static char site; dxmt::LensFault(kind, &site, text); } while (0)
#else
#define PVG_LENS(kind, text) ((void)0)
#endif
