// SPDX-License-Identifier: MIT
// As much of Windows, Direct3D and umd_inner.h as umd_async.c takes, on another
// system. Only for async_close_test.c. Time runs SCALE times as fast.
#ifndef FAKE_UMD11_H
#define FAKE_UMD11_H

#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define SCALE 40

typedef int BOOL;
typedef uint32_t UINT, ULONG, DWORD, D3DKMT_HANDLE;
typedef int32_t LONG, HRESULT, NTSTATUS;
typedef int64_t LONG64;
typedef unsigned long long UINT64, ULONG64;
typedef void *HANDLE, *HMODULE;
typedef const void *LPCWSTR;
typedef uintptr_t ULONG_PTR;
#define TRUE 1
#define FALSE 0
#define WINAPI
#define INFINITE 0xffffffffu
#define WAIT_OBJECT_0 0u
#define WAIT_TIMEOUT 258u
#define S_OK 0
#define E_FAIL ((HRESULT)0x80004005)
#define SUCCEEDED(hr) ((HRESULT)(hr) >= 0)
#define FAILED(hr) ((HRESULT)(hr) < 0)
#define THREAD_PRIORITY_HIGHEST 2
#define GENERIC_ALL 0x10000000u

#define InterlockedExchange(p, v) __atomic_exchange_n(p, v, __ATOMIC_SEQ_CST)
#define InterlockedExchange64(p, v) __atomic_exchange_n(p, v, __ATOMIC_SEQ_CST)
#define InterlockedDecrement(p) __atomic_sub_fetch(p, 1, __ATOMIC_SEQ_CST)
#define InterlockedOr(p, v) __atomic_fetch_or(p, v, __ATOMIC_SEQ_CST)
#define InterlockedAnd(p, v) __atomic_fetch_and(p, v, __ATOMIC_SEQ_CST)
#define InterlockedIncrement(p) __atomic_add_fetch(p, 1, __ATOMIC_SEQ_CST)
static inline LONG InterlockedCompareExchange(volatile LONG *p, LONG v, LONG old)
{
	__atomic_compare_exchange_n(p, &old, v, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
	return old;
}
static inline LONG64 InterlockedCompareExchange64(volatile LONG64 *p, LONG64 v, LONG64 old)
{
	__atomic_compare_exchange_n(p, &old, v, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
	return old;
}

HANDLE CreateEventW(void *security, BOOL manual, BOOL set, const void *name);
BOOL SetEvent(HANDLE h);
BOOL ResetEvent(HANDLE h);
void CloseHandle(HANDLE h);
HANDLE CreateThread(void *security, size_t stack, DWORD (*run)(void *), void *arg, DWORD flags, DWORD *id);
DWORD WaitForMultipleObjects(DWORD count, const HANDLE *h, BOOL all, DWORD ms);
static inline DWORD WaitForSingleObject(HANDLE h, DWORD ms) { return WaitForMultipleObjects(1, &h, FALSE, ms); }
static inline void Sleep(DWORD ms) { usleep(ms * 1000 / SCALE + 1); }
#define GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS 4
BOOL GetModuleHandleExW(DWORD flags, LPCWSTR address, HMODULE *out);
BOOL FreeLibrary(HMODULE m);
_Noreturn void FreeLibraryAndExitThread(HMODULE m, DWORD code);
static inline HANDLE GetCurrentThread(void) { return NULL; }
static inline BOOL SetThreadPriority(HANDLE h, int p) { (void)h; (void)p; return TRUE; }
DWORD GetEnvironmentVariableA(const char *name, char *out, DWORD size);

// The kernel, and the second device that may signal the fence.
typedef struct { D3DKMT_HANDLE hAdapter; } D3DKMT_ADAPTERINFO, D3DKMT_CLOSEADAPTER;
typedef struct { ULONG NumAdapters; D3DKMT_ADAPTERINFO *pAdapters; } D3DKMT_ENUMADAPTERS2;
typedef struct { D3DKMT_HANDLE hAdapter; int Type; void *pPrivateDriverData; UINT PrivateDriverDataSize; } D3DKMT_ESCAPE;
typedef struct { D3DKMT_HANDLE hSyncObject; } D3DKMT_DESTROYSYNCHRONIZATIONOBJECT, D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT;
typedef struct { D3DKMT_HANDLE hDevice; } D3DKMT_DESTROYDEVICE;
typedef struct { D3DKMT_HANDLE hAdapter, hDevice; } D3DKMT_CREATEDEVICE;
typedef struct { HANDLE hNtHandle; D3DKMT_HANDLE hDevice, hSyncObject; struct { UINT Shared, NtSecuritySharing; } Flags; }
	D3DKMT_OPENSYNCOBJECTFROMNTHANDLE2;
typedef struct { D3DKMT_HANDLE hDevice; UINT ObjectCount; const D3DKMT_HANDLE *ObjectHandleArray;
	const UINT64 *FenceValueArray; } D3DKMT_SIGNALSYNCHRONIZATIONOBJECTFROMCPU;
typedef struct { int unused; } OBJECT_ATTRIBUTES;
#define D3DKMT_ESCAPE_DRIVERPRIVATE 0
#define InitializeObjectAttributes(a, b, c, d, e) ((a)->unused = 0)
NTSTATUS D3DKMTEnumAdapters2(D3DKMT_ENUMADAPTERS2 *e);
NTSTATUS D3DKMTEscape(const D3DKMT_ESCAPE *e);
NTSTATUS D3DKMTCloseAdapter(const D3DKMT_CLOSEADAPTER *c);
NTSTATUS D3DKMTCreateDevice(D3DKMT_CREATEDEVICE *c);
NTSTATUS D3DKMTDestroyDevice(const D3DKMT_DESTROYDEVICE *d);
NTSTATUS D3DKMTShareObjects(UINT n, const D3DKMT_HANDLE *o, OBJECT_ATTRIBUTES *a, DWORD access, HANDLE *nt);
NTSTATUS D3DKMTOpenSyncObjectFromNtHandle2(D3DKMT_OPENSYNCOBJECTFROMNTHANDLE2 *o);
NTSTATUS D3DKMTDestroySynchronizationObject(const D3DKMT_DESTROYSYNCHRONIZATIONOBJECT *d);
NTSTATUS D3DKMTSignalSynchronizationObjectFromCpu(const D3DKMT_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *s);

#define RUXNWDDM_ESCAPE_MAGIC 1u
#define RUXNWDDM_ESCAPE_VERSION 1u
#define RUXNWDDM_ESCAPE_BLT_DEST 1u
struct ruxnwddm_escape_blt_dest { struct { UINT magic, version, command, status; } header; };

// The runtime's callbacks.
#define D3DDDI_MONITORED_FENCE 5
typedef struct { struct { int Type; struct { UINT Shared, NtSecuritySharing; } Flags;
	struct { UINT64 InitialFenceValue; void *FenceValueCPUVirtualAddress; } MonitoredFence; } Info;
	D3DKMT_HANDLE hSyncObject; } D3DDDICB_CREATESYNCHRONIZATIONOBJECT2;
typedef struct { UINT ObjectCount; const D3DKMT_HANDLE *ObjectHandleArray; const UINT64 *FenceValueArray; }
	D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU;
typedef struct { HANDLE hContext; UINT ObjectCount; const D3DKMT_HANDLE *ObjectHandleArray;
	const UINT64 *MonitoredFenceValueArray; } D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU;
typedef HRESULT (*PFND3DDDI_SIGNALSYNCHRONIZATIONOBJECTFROMCPUCB)(HANDLE, const D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *);
typedef struct {
	HRESULT (*pfnCreateSynchronizationObject2Cb)(HANDLE, D3DDDICB_CREATESYNCHRONIZATIONOBJECT2 *);
	HRESULT (*pfnSignalSynchronizationObjectFromCpuCb)(HANDLE, const D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *);
	HRESULT (*pfnWaitForSynchronizationObjectFromGpuCb)(HANDLE, const D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU *);
	HRESULT (*pfnDestroySynchronizationObjectCb)(HANDLE, const D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT *);
} D3DDDI_DEVICECALLBACKS;

// DXMT's context: Flush1 has the event set when the GPU is through.
typedef struct { int refs; } ID3D11DeviceContext1, ID3D11DeviceContext3;
typedef struct { int unused; } ID3D11Device1;
enum { D3D11_CONTEXT_TYPE_ALL };
static const int IID_ID3D11DeviceContext3;
HRESULT ID3D11DeviceContext1_QueryInterface(ID3D11DeviceContext1 *c, const int *iid, void **out);
void ID3D11DeviceContext3_Release(ID3D11DeviceContext3 *c);
void ID3D11DeviceContext3_Flush1(ID3D11DeviceContext3 *c, int type, HANDLE event);

#define UMD_SURFSYNC_FRAME_MAX 32
struct lens_present { ULONG64 frame; };
#define LENS_DEEP 2
#define lens_enabled(keyword) 0
#define umd_arm_present(ev, p) ((void)0)
struct umd_async;
typedef struct {
	const D3DDDI_DEVICECALLBACKS *kt;
	struct { HANDLE handle; } runtime;
	ID3D11Device1 *inner;
	ID3D11DeviceContext1 *context_inner;
	HANDLE context;
	pthread_mutex_t lock;
	struct umd_async *async;
	ULONG64 sync_reads[UMD_SURFSYNC_FRAME_MAX], sync_writes[UMD_SURFSYNC_FRAME_MAX];
	UINT sync_read_count, sync_write_count;
} UMD_DEVICE;
#define umd_zero(p, n) memset(p, 0, n)
#define umd_copy memcpy
#define umd_alloc malloc
#define umd_free free
void umd_logf(const char *format, ...);
static inline void umd_lock(UMD_DEVICE *d) { pthread_mutex_lock(&d->lock); }
static inline void umd_unlock(UMD_DEVICE *d) { pthread_mutex_unlock(&d->lock); }
void umd_surfsync_read_end(ULONG64 token);
void umd_surfsync_write_end(ULONG64 token);
void umd_surfsync_log_stats(const char *who);

#endif
