// SPDX-License-Identifier: LGPL-2.1-or-later
#pragma once
#include "util_d3dkmt.h"
#include <atomic>
#include <memory>

namespace dxmt {
// Published D3DKMT CPU wait/signal layouts (llvm-mingw has no d3dkmthk.h).
struct PvgFenceWait {
  D3DKMT_HANDLE device;
  UINT count;
  const D3DKMT_HANDLE *objects;
  const UINT64 *values;
  HANDLE event;
  UINT flags;
};
struct PvgFenceSignal {
  D3DKMT_HANDLE device;
  UINT count;
  const D3DKMT_HANDLE *objects;
  const UINT64 *values;
  UINT flags;
};
extern "C" __declspec(dllimport) NTSTATUS WINAPI D3DKMTWaitForSynchronizationObjectFromCpu(const PvgFenceWait *);
extern "C" __declspec(dllimport) NTSTATUS WINAPI D3DKMTSignalSynchronizationObjectFromCpu(const PvgFenceSignal *);

struct PvgSharedFence {
  D3DKMT_HANDLE device = 0, object = 0;
  UINT64 *mapped = nullptr;

  ~PvgSharedFence() {
    if (object) {
      D3DKMT_DESTROYSYNCHRONIZATIONOBJECT destroy{object};
      D3DKMTDestroySynchronizationObject(&destroy);
    }
  }

  HRESULT create(UINT64 initial, D3D11_FENCE_FLAG flags) {
    D3DKMT_CREATESYNCHRONIZATIONOBJECT2 req{};
    req.hDevice = device;
    req.Info.Type = D3DDDI_MONITORED_FENCE;
    req.Info.Flags.Shared = req.Info.Flags.NtSecuritySharing = 1;
    req.Info.Flags.CrossAdapter = !!(flags & D3D11_FENCE_FLAG_SHARED_CROSS_ADAPTER);
    req.Info.MonitoredFence.InitialFenceValue = initial;
    NTSTATUS status = D3DKMTCreateSynchronizationObject2(&req);
    if (status < 0) return HRESULT_FROM_NT(status);
    object = req.hSyncObject;
    mapped = static_cast<UINT64 *>(req.Info.MonitoredFence.FenceValueCPUVirtualAddress);
    return mapped ? S_OK : E_FAIL;
  }

  HRESULT open(HANDLE handle) {
    D3DKMT_OPENSYNCOBJECTFROMNTHANDLE2 req{};
    req.hDevice = device;
    req.hNtHandle = handle;
    NTSTATUS status = D3DKMTOpenSyncObjectFromNtHandle2(&req);
    if (status < 0) return HRESULT_FROM_NT(status);
    object = req.hSyncObject;
    mapped = static_cast<UINT64 *>(req.MonitoredFence.FenceValueCPUVirtualAddress);
    return mapped ? S_OK : E_INVALIDARG;
  }

  HRESULT wait(UINT64 value, HANDLE event) const {
    PvgFenceWait req{device, 1, &object, &value, event, 0};
    NTSTATUS status = D3DKMTWaitForSynchronizationObjectFromCpu(&req);
    return status < 0 ? HRESULT_FROM_NT(status) : S_OK;
  }

  NTSTATUS signal(UINT64 value) const {
    PvgFenceSignal req{device, 1, &object, &value, 4}; // AllowFenceRewind
    return D3DKMTSignalSynchronizationObjectFromCpu(&req);
  }
};
}
