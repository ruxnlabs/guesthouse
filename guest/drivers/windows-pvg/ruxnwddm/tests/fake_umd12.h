// SPDX-License-Identifier: MIT
// Stands in for umd12.h and Windows, so that the driver's own queue code
// (umd12_async.c, umd12_cmdqueue.c, umd12_loss.c) runs on another system. Only
// for tests/queue_loss_test.c. Time runs SCALE times as fast.
#ifndef FAKE_UMD12_H
#define FAKE_UMD12_H
#define RUXNWDDM_UMD12_H
#define RUXNWDDM_UMD12_TRACE_H

#include <assert.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define SCALE 50

typedef int BOOL;
typedef uint32_t UINT, ULONG, DWORD, D3DKMT_HANDLE;
typedef int32_t LONG, HRESULT;
typedef int64_t LONG64, LONGLONG;
typedef uint64_t ULONGLONG;
typedef unsigned long long UINT64, ULONG64;
typedef uintptr_t SIZE_T, ULONG_PTR;
typedef unsigned char BYTE;
typedef void *HANDLE;
typedef union { int64_t QuadPart; } LARGE_INTEGER;
typedef struct { atomic_int held; } SRWLOCK;
#define TRUE 1
#define FALSE 0
#define WINAPI
#define APIENTRY
#define CALLBACK
#define INFINITE 0xffffffffu
#define WAIT_OBJECT_0 0u
#define WAIT_TIMEOUT 258u
#define WAIT_FAILED 0xffffffffu
#define S_OK 0
#define E_FAIL ((HRESULT)0x80004005)
#define E_NOTIMPL ((HRESULT)0x80004001)
#define E_OUTOFMEMORY ((HRESULT)0x8007000e)
#define DXGI_ERROR_DEVICE_REMOVED ((HRESULT)0x887a0005)
#define D3DDDIERR_DEVICEREMOVED ((HRESULT)0x88760870)
#define SUCCEEDED(hr) ((HRESULT)(hr) >= 0)
#define FAILED(hr) ((HRESULT)(hr) < 0)
#define UNREFERENCED_PARAMETER(x) ((void)(x))
#define ARRAYSIZE(a) (sizeof(a) / sizeof((a)[0]))
#define THREAD_PRIORITY_HIGHEST 2

// Interlocked operations and locks.
#define InterlockedExchange(p, v) __atomic_exchange_n(p, v, __ATOMIC_SEQ_CST)
#define InterlockedExchange64(p, v) __atomic_exchange_n(p, v, __ATOMIC_SEQ_CST)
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
static inline void AcquireSRWLockExclusive(SRWLOCK *l)
{
	while (atomic_exchange(&l->held, 1))
		sched_yield();
}
static inline void ReleaseSRWLockExclusive(SRWLOCK *l) { atomic_store(&l->held, 0); }
#define AcquireSRWLockShared AcquireSRWLockExclusive
#define ReleaseSRWLockShared ReleaseSRWLockExclusive

// Events and threads: one lock for all of them.
struct object { BOOL set, manual; pthread_t thread; DWORD (*run)(void *); void *arg; };
extern pthread_mutex_t objects_lock;
extern pthread_cond_t objects_moved;
HANDLE CreateEventW(void *security, BOOL manual, BOOL set, const void *name);
BOOL SetEvent(HANDLE h);
void CloseHandle(HANDLE h);
HANDLE CreateThread(void *security, SIZE_T stack, DWORD (*run)(void *), void *arg, DWORD flags, DWORD *id);
DWORD WaitForMultipleObjects(DWORD count, const HANDLE *h, BOOL all, DWORD ms);
static inline DWORD WaitForSingleObject(HANDLE h, DWORD ms) { return WaitForMultipleObjects(1, &h, FALSE, ms); }
static inline void Sleep(DWORD ms) { usleep(ms * 1000 / SCALE + 1); }
static inline HANDLE GetCurrentThread(void) { return NULL; }
static inline DWORD GetCurrentThreadId(void)
{
	static _Atomic DWORD last;
	static __thread DWORD id;

	return id ? id : (id = atomic_fetch_add(&last, 1) + 1);
}
static inline ULONGLONG GetTickCount64(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return ((ULONGLONG)t.tv_sec * 1000000000 + (ULONGLONG)t.tv_nsec) / (1000000 / SCALE);
}
static inline BOOL SetThreadPriority(HANDLE h, int p) { (void)h; (void)p; return TRUE; }
static inline DWORD GetEnvironmentVariableA(const char *n, char *b, DWORD s) { (void)n; (void)b; (void)s; return 0; }
static inline BOOL QueryPerformanceCounter(LARGE_INTEGER *v) { v->QuadPart = 0; return TRUE; }
static inline BOOL QueryPerformanceFrequency(LARGE_INTEGER *v) { v->QuadPart = 1; return TRUE; }
static inline int MulDiv(int a, int b, int c) { return (int)((int64_t)a * b / c); }

#include "umd12_surf_rtv.h"
#include "umd12_fence_ops.h"

// The inner device: a fence the GPU raises, and a queue.
typedef struct { UINT64 value; struct { UINT64 at; HANDLE event; } asked[64]; unsigned count; } ID3D12Fence;
typedef struct { int unused; } ID3D12CommandQueue, ID3D12Device, ID3D12Resource, ID3D12CommandList;
UINT64 ID3D12Fence_GetCompletedValue(ID3D12Fence *f);
HRESULT ID3D12Fence_SetEventOnCompletion(ID3D12Fence *f, UINT64 value, HANDLE event);
HRESULT ID3D12CommandQueue_Signal(ID3D12CommandQueue *q, ID3D12Fence *f, UINT64 value);
void ID3D12CommandQueue_ExecuteCommandLists(ID3D12CommandQueue *q, UINT n, ID3D12CommandList **lists);
#define D3D12_FENCE_FLAG_NONE 0
static const int IID_ID3D12Fence = 0;
static inline HRESULT ID3D12Device_CreateFence(ID3D12Device *d, UINT64 init, int flags, const int *iid, void **out)
{
	(void)d; (void)init; (void)flags; (void)iid; (void)out;
	return E_NOTIMPL;
}
static inline HRESULT ID3D12CommandQueue_Wait(ID3D12CommandQueue *q, ID3D12Fence *f, UINT64 value)
{
	(void)q; (void)f; (void)value;
	return E_NOTIMPL;
}
#define D3D12_DESCRIPTOR_HEAP_TYPE_RTV 0
static inline UINT ID3D12Device_GetDescriptorHandleIncrementSize(ID3D12Device *d, int t) { (void)d; (void)t; return 1; }
typedef unsigned D3D12_RESOURCE_STATES, D3D12_COMMAND_LIST_TYPE;
enum { D3D12_RESOURCE_STATE_PRESENT = 0, D3D12_RESOURCE_STATE_RENDER_TARGET = 4, D3D12_RESOURCE_STATE_UNORDERED_ACCESS = 8,
       D3D12_RESOURCE_STATE_COPY_DEST = 0x400, D3D12_RESOURCE_STATE_RESOLVE_DEST = 0x1000 };

// The runtime and the kernel, as far as the driver calls them.
#define D3DDDI_MONITORED_FENCE 5
typedef struct { struct { int Type; struct { UINT64 InitialFenceValue; void *FenceValueCPUVirtualAddress; } MonitoredFence; } Info;
	D3DKMT_HANDLE hSyncObject; } D3DDDICB_CREATESYNCHRONIZATIONOBJECT2;
typedef struct { D3DKMT_HANDLE hSyncObject; } D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT;
typedef struct { UINT ObjectCount; const D3DKMT_HANDLE *ObjectHandleArray; const UINT64 *FenceValueArray; }
	D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU;
typedef struct { HANDLE hContext; UINT ObjectCount; const D3DKMT_HANDLE *ObjectHandleArray;
	const UINT64 *MonitoredFenceValueArray; } D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU;
typedef struct {
	HRESULT (*pfnCreateSynchronizationObject2Cb)(HANDLE, D3DDDICB_CREATESYNCHRONIZATIONOBJECT2 *);
	HRESULT (*pfnSignalSynchronizationObjectFromCpuCb)(HANDLE, const D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *);
	HRESULT (*pfnWaitForSynchronizationObjectFromGpuCb)(HANDLE, const D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU *);
	HRESULT (*pfnDestroySynchronizationObjectCb)(HANDLE, const D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT *);
} D3DDDI_DEVICECALLBACKS;
typedef struct { void *handle; } D3D12DDI_HRTDEVICE, D3D12DDI_HRTCOMMANDQUEUE;
typedef struct { void *pDrvPrivate; } D3D12DDI_HCOMMANDQUEUE, D3D12DDI_HCOMMANDLIST;
typedef struct { SIZE_T ptr; } D3D12DDI_CPU_DESCRIPTOR_HANDLE;
typedef struct { D3D12DDI_HCOMMANDLIST Fence; UINT64 Value; UINT PhysicalAdapterMask; } D3D12DDIARG_FENCE_OPERATION;
typedef struct {
	void (*pfnExecuteCommandLists)(D3D12DDI_HCOMMANDQUEUE, UINT, const D3D12DDI_HCOMMANDLIST *);
	void (*pfnSignalFence)(D3D12DDI_HCOMMANDQUEUE, D3D12DDIARG_FENCE_OPERATION *);
	void (*pfnWaitForFence)(D3D12DDI_HCOMMANDQUEUE, D3D12DDIARG_FENCE_OPERATION *);
} D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001;

// The driver's own structures, as far as these files use them.
#define UMD12_ASYNC_QUEUES 16
#define UMD12_SURF_RTV_MAX 4
#define UMD12_CL_SYNC_MAX 4
#define UMD12_Q_SYNC_MAX 8
struct umd_frame_cap { volatile LONG owed; };
struct umd12_surf_rtv { SIZE_T cpu_ptr; ULONG64 token; };
struct umd12_command_queue;
typedef struct {
	D3D12DDI_HRTDEVICE runtime;
	const D3DDDI_DEVICECALLBACKS *kt;
	ID3D12Device *inner;
	volatile LONG removed, loss_told, loss_teller;
	SRWLOCK async_lock;
	struct umd12_command_queue *async_queues[UMD12_ASYNC_QUEUES];
	SRWLOCK surf_rtv_lock;
	struct umd12_surf_rtv_bounds surf_rtv_bounds;
	struct umd12_surf_rtv surf_rtvs[UMD12_SURF_RTV_MAX];
	volatile LONG surf_rtv_count;
	UINT rtv_inc;
} UMD12_DEVICE;
typedef struct umd12_command_queue {
	ID3D12CommandQueue *inner;
	ID3D12Fence *internal_fence;
	HANDLE internal_event;
	UINT64 internal_value;
	HANDLE kernel_ctx;
	D3D12DDI_HRTCOMMANDQUEUE runtime;
	UMD12_DEVICE *dev;
	struct umd12_async *async;
	volatile LONG unmarked_wait;
	ULONG64 active_writes[UMD12_Q_SYNC_MAX];
	UINT active_write_holds[UMD12_Q_SYNC_MAX], active_write_count;
	struct umd_frame_cap frame_cap;
} UMD12_COMMAND_QUEUE;
typedef struct {
	UMD12_DEVICE *dev;
	ID3D12CommandList *inner;
	BOOL has_present;
	ULONG64 write_tokens[UMD12_CL_SYNC_MAX], release_tokens[UMD12_CL_SYNC_MAX];
	UINT write_token_count, release_token_count;
} UMD12_COMMAND_LIST;
typedef struct { ULONG64 surface_token; } UMD12_RESOURCE;
typedef struct {
	UMD12_DEVICE *dev;
	ID3D12Fence *inner;
	SRWLOCK inner_lock;
	uint64_t inner_values[UMD12_FENCE_RING_SIZE];
	uint32_t inner_value_head;
	uint32_t inner_value_count;
	uint64_t inner_min_signalled;
	uint64_t inner_evicted_max;
	volatile int64_t inner_signalled;
	UINT64 last_value;
} UMD12_FENCE;
extern BOOL umd12_async_on;
enum { UMD12_ST_EXECUTE, UMD12_ST_LISTS, UMD12_ST_SIGNALS, UMD12_ST_WAITS, UMD12_ST_DRAIN_US, UMD12_ST_MARKS, UMD12_ST_MARKS_MOST,
       UMD12_ST_MARK_TIMEOUTS, UMD12_ST_BOUND_WAITS, UMD12_ST_BOUND_US, UMD12_ST_PRESENT_ORDERS };
#define umd12_stats_on FALSE
#define umd12_views_on FALSE
#define umd12_stat_most(...) ((void)0)
#define umd12_stats_gap(kind, us) ((void)(us))
static inline void umd12_nothing(int first, ...) { (void)first; }
#define umd12_count(...) umd12_nothing(0, __VA_ARGS__)
#define umd_logf(...) umd12_nothing(0, __VA_ARGS__)
#define umd_surfsync_log_stats(who) ((void)0)
#define umd12_own_list_forget_queue(q) ((void)(q))
#define umd_surfsync_write_begin(token) ((void)(token))
#define umd_surfsync_write_end(token) ((void)(token))
#define umd_surfsync_write_rearm(token) ((void)(token), FALSE)
#define umd_frame_cap_turn(cap) ((void)(cap))
#define umd12_fill_tiled_queue(f) ((void)(f))
#define umd12_tr_execute(q, n, l) ((void)(q), (void)(n), (void)(l), FALSE)
#define umd_zero(p, n) memset(p, 0, n)
#define umd_copy(d, s, n) memcpy(d, s, n)
#define umd12_lock(dev) ((void)(dev))
#define umd12_unlock(dev) ((void)(dev))
#define umd_alloc malloc
#define umd_free free
void umd12_async_queue_start(UMD12_COMMAND_QUEUE *q);
void umd12_async_queue_stop(UMD12_COMMAND_QUEUE *q);
UINT64 umd12_async_mark(UMD12_COMMAND_QUEUE *q);
BOOL umd12_async_wait(UMD12_COMMAND_QUEUE *q, UINT64 value, HANDLE event);
void umd12_async_release_write(UMD12_COMMAND_QUEUE *q, ULONG64 token, UINT64 mark_v);
#if !defined(BEFORE)
BOOL umd12_queue_drain(UMD12_COMMAND_QUEUE *q);
void umd12_tell_removed(UMD12_DEVICE *dev);
#endif
void umd12_q_write_release_all(UMD12_COMMAND_QUEUE *q);
BOOL umd12_inner_gpu_lost(UMD12_DEVICE *dev);
BOOL umd_process_ending(void);
BOOL umd12_report_loss(UMD12_DEVICE *dev);
void umd12_queue_loss_report(UMD12_DEVICE *dev);
BOOL umd12_is_removed(UMD12_DEVICE *dev);
void umd12_set_removed(UMD12_DEVICE *dev);
HRESULT umd12_error(UMD12_DEVICE *dev, HRESULT hr, const char *what);
#endif
