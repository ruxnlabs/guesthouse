// SPDX-License-Identifier: LGPL-2.1-or-later
#pragma once
#include "util_d3dkmt.h"
#include <string>

namespace dxmt {
class SharedObjectAttributes {
  std::wstring path_;
  UNICODE_STRING name_{};
public:
  OBJECT_ATTRIBUTES attr{};
  bool init(const WCHAR *name, const SECURITY_ATTRIBUTES *security = nullptr) {
    attr.Length = sizeof(attr);
    if (security) {
      attr.SecurityDescriptor = security->lpSecurityDescriptor;
      if (security->bInheritHandle) attr.Attributes |= 2; // OBJ_INHERIT
    }
    if (!name) return true;
    DWORD session;
    if (!ProcessIdToSessionId(GetCurrentProcessId(), &session)) return false;
    bool global = wcsncmp(name, L"Global\\", 7) == 0;
    if (global) name += 7;
    else if (wcsncmp(name, L"Local\\", 6) == 0) name += 6;
    if (!*name || wcschr(name, L'\\')) return false;
    path_ = global || !session ? L"\\BaseNamedObjects\\" :
        L"\\Sessions\\" + std::to_wstring(session) + L"\\BaseNamedObjects\\";
    path_ += name;
    if (path_.size() >= USHRT_MAX / sizeof(WCHAR)) return false;
    name_.Length = USHORT(path_.size() * sizeof(WCHAR));
    name_.MaximumLength = name_.Length + sizeof(WCHAR);
    name_.Buffer = path_.data();
    attr.ObjectName = &name_;
    return true;
  }
};

inline HRESULT shareObject(D3DKMT_HANDLE object, const SECURITY_ATTRIBUTES *security, DWORD access,
                           const WCHAR *name, HANDLE *out) {
  if (!out) return E_POINTER;
  *out = nullptr;
  SharedObjectAttributes attributes;
  if (!object || !attributes.init(name, security)) return E_INVALIDARG;
  NTSTATUS status = D3DKMTShareObjects(1, &object, &attributes.attr, access, out);
  if (status == LONG(0xc0000035)) return DXGI_ERROR_NAME_ALREADY_EXISTS;
  return status < 0 ? HRESULT_FROM_NT(status) : S_OK;
}
}
