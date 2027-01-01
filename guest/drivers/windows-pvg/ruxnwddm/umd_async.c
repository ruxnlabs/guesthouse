// SPDX-License-Identifier: MIT
//
// Present on Direct3D 11 returns without waiting for the GPU (on by default;
// set RUXNUMD_D3D11_ASYNC_PRESENT=0 to opt out), while dxgkrnl still shows
// each frame only once the inner device has finished drawing (and any blt/
// conversion draw queued on dev->context_inner) for it.
//
// Same GPU-timeline design as umd12_async.c, keyed on DXMT's Flush1 event
// binding (cmd_queue.GetCurrentEventSeqId(), which signals even when no new
// dirty ops were encoded):
//  1. Before PresentCb, dev->context_inner calls Flush1(ALL, slot_ev[v & 3]);
//  2. The device's kernel context waits on the GPU for a WDDM monitored
//     fence (kfence) to reach v + 1, then calls PresentCb and returns;
//  3. The completer thread waits on slot_ev[next & 3] and signals kfence from
//     the CPU once the GPU finishes value next.
// No kernel driver changes needed; at most UMD_ASYNC_MOST_FRAMES presents may
// be outstanding before the caller waits for the oldest to retire.
//
// A blt present (a window, or a game Windows keeps in a borderless window
// while it believes it is full screen) cannot take step 3 as it stands: its
// PresentCb holds the device while it waits for the kernel context to reach
// the present, so a signal through that device never runs and both stand
// still (seen with outprobe, 2026-12-12). So the fence is
// made shared, opened on a second kernel device of this process, and
// signalled there, which PresentCb does not hold; blt presents then take the
// same path as flips (RUXNUMD_D3D11_ASYNC_BLT=0 opts out: they wait on the
// CPU again, as they do when the second device cannot be made).

#include "umd_inner.h"
#include <d3d11_3.h>
#include <winternl.h>
#include <d3dkmthk.h>

#define UMD_ASYNC_SLOTS		4
#define UMD_ASYNC_MOST_FRAMES	3
#define UMD_ASYNC_TIMEOUT_MS	8000
#define UMD_ASYNC_STOP_MS	8000
#define UMD_ASYNC_GONE_MS	100

// The door to the runtime's callback, which needs the runtime's device.
#define DOOR_INSIDE	1	// somebody is in there
#define DOOR_SHUT	2	// the device goes: nobody gets in any more

struct umd_async_sync {
	ULONG64 reads[UMD_SURFSYNC_FRAME_MAX];
	UINT read_count;
	ULONG64 writes[UMD_SURFSYNC_FRAME_MAX];
	UINT write_count;
};

// Held by two, the device and its completer. The completer never touches the
// device: the close waits for it, but not for ever, and what both use goes with
// the last of them.
struct umd_async {
	volatile LONG refs;
	HMODULE module;			// this DLL, held by the completer
	PFND3DDDI_SIGNALSYNCHRONIZATIONOBJECTFROMCPUCB signal;	// the runtime's, and
	HANDLE runtime;			// its device, behind the door
	volatile LONG door;
	ID3D11DeviceContext3 *ctx3;	// the device's side only
	D3DKMT_HANDLE kfence;		// monitored fence: frame seq + 1
	D3DKMT_HANDLE far_adapter;	// the second kernel device, its adapter
	D3DKMT_HANDLE far_device;	// and the fence as opened on it (0: none)
	D3DKMT_HANDLE far_fence;
	const volatile UINT64 *fence_value;	// the fence as the CPU reads it
	BOOL blt;			// blt presents are ordered on the GPU too
	UINT64 seq;			// last issued frame sequence
	volatile LONG64 issued;		// latest seq with a queued GPU wait
	volatile LONG64 signalled;	// latest seq signalled to kfence
	HANDLE slot_ev[UMD_ASYNC_SLOTS];
	struct umd_async_sync slot_sync[UMD_ASYNC_SLOTS];
	HANDLE wake;
	HANDLE room;
	HANDLE ready;
	HANDLE quit;			// set with stop, ends the wait for a frame
	HANDLE ended;			// the completer has done all it will do
	HANDLE thread;
	volatile LONG stop;
	volatile LONG trial_ok;
	LONG timeouts;
	LONG signal_failures;
	LONG64 marks;
	LONG64 bound_waits;
};

static BOOL async_enabled(void)
{
	char value[4];
	DWORD n = GetEnvironmentVariableA("RUXNUMD_D3D11_ASYNC_PRESENT", value, sizeof(value));

	return !(n == 1 && value[0] == '0');
}

static BOOL env_is(const char *name, char want)
{
	char value[4];

	return GetEnvironmentVariableA(name, value, sizeof(value)) == 1 && value[0] == want;
}

// Our adapter among the system's: the one whose driver answers an escape
// with our magic (wddmtool.c). Every other adapter handle is closed.
static D3DKMT_HANDLE far_adapter(void)
{
	D3DKMT_ADAPTERINFO list[16];
	D3DKMT_ENUMADAPTERS2 en;
	D3DKMT_HANDLE ours = 0;
	ULONG i;

	umd_zero(&en, sizeof(en));
	en.NumAdapters = 16;
	en.pAdapters = list;
	if (D3DKMTEnumAdapters2(&en) < 0)
		return 0;
	for (i = 0; i < en.NumAdapters; i++) {
		struct ruxnwddm_escape_blt_dest q;
		D3DKMT_CLOSEADAPTER close = { list[i].hAdapter };
		D3DKMT_ESCAPE esc;

		umd_zero(&q, sizeof(q));
		q.header.magic = RUXNWDDM_ESCAPE_MAGIC;
		q.header.version = RUXNWDDM_ESCAPE_VERSION;
		q.header.command = RUXNWDDM_ESCAPE_BLT_DEST;
		q.header.status = ~0u;
		umd_zero(&esc, sizeof(esc));
		esc.hAdapter = list[i].hAdapter;
		esc.Type = D3DKMT_ESCAPE_DRIVERPRIVATE;
		esc.pPrivateDriverData = &q;
		esc.PrivateDriverDataSize = sizeof(q);
		if (!ours && D3DKMTEscape(&esc) >= 0 && q.header.magic == RUXNWDDM_ESCAPE_MAGIC && !q.header.status)
			ours = list[i].hAdapter;
		else
			D3DKMTCloseAdapter(&close);
	}
	return ours;
}

static void far_close(struct umd_async *a)
{
	D3DKMT_DESTROYSYNCHRONIZATIONOBJECT so = { a->far_fence };
	D3DKMT_DESTROYDEVICE dd = { a->far_device };
	D3DKMT_CLOSEADAPTER close = { a->far_adapter };

	if (a->far_fence)
		D3DKMTDestroySynchronizationObject(&so);
	if (a->far_device)
		D3DKMTDestroyDevice(&dd);
	if (a->far_adapter)
		D3DKMTCloseAdapter(&close);
	a->far_fence = a->far_device = a->far_adapter = 0;
}

// The shared fence, opened on a kernel device of our own.
static BOOL far_open(struct umd_async *a)
{
	D3DKMT_OPENSYNCOBJECTFROMNTHANDLE2 open;
	D3DKMT_CREATEDEVICE cd;
	OBJECT_ATTRIBUTES attr;
	HANDLE nt = NULL;
	NTSTATUS status;

	InitializeObjectAttributes(&attr, NULL, 0, NULL, NULL);
	status = D3DKMTShareObjects(1, &a->kfence, &attr, GENERIC_ALL, &nt);
	if (status < 0) {
		umd_logf("umd async: the fence could not be shared (status=%x)", (ULONG64)(ULONG)status);
		return FALSE;
	}
	a->far_adapter = far_adapter();
	umd_zero(&cd, sizeof(cd));
	cd.hAdapter = a->far_adapter;
	status = a->far_adapter ? D3DKMTCreateDevice(&cd) : -1;
	if (status >= 0) {
		a->far_device = cd.hDevice;
		umd_zero(&open, sizeof(open));
		open.hNtHandle = nt;
		open.hDevice = a->far_device;
		open.Flags.Shared = 1;
		open.Flags.NtSecuritySharing = 1;
		status = D3DKMTOpenSyncObjectFromNtHandle2(&open);
		if (status >= 0)
			a->far_fence = open.hSyncObject;
	}
	CloseHandle(nt);
	if (!a->far_fence) {
		umd_logf("umd async: no second device for the fence (status=%x)", (ULONG64)(ULONG)status);
		far_close(a);
		return FALSE;
	}
	return TRUE;
}

static BOOL kernel_signal(struct umd_async *a, UINT64 v)
{
	D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU s;
	UINT64 value = v + 1;
	HRESULT hr;

	if (a->far_fence) {
		D3DKMT_SIGNALSYNCHRONIZATIONOBJECTFROMCPU f;
		NTSTATUS status;

		umd_zero(&f, sizeof(f));
		f.hDevice = a->far_device;
		f.ObjectCount = 1;
		f.ObjectHandleArray = &a->far_fence;
		f.FenceValueArray = &value;
		status = D3DKMTSignalSynchronizationObjectFromCpu(&f);
		if (status >= 0)
			return TRUE;
		if (InterlockedIncrement(&a->signal_failures) <= 4)
			umd_logf("umd async: FAILED to signal the fence on the second device to %u (status=%x)", v,
				 (ULONG64)(ULONG)status);
		return FALSE;
	}
	if (InterlockedCompareExchange(&a->door, DOOR_INSIDE, 0))
		return FALSE;
	umd_zero(&s, sizeof(s));
	s.ObjectCount = 1;
	s.ObjectHandleArray = &a->kfence;
	s.FenceValueArray = &value;
	hr = a->signal(a->runtime, &s);
	InterlockedAnd(&a->door, ~DOOR_INSIDE);
	if (SUCCEEDED(hr))
		return TRUE;
	if (InterlockedIncrement(&a->signal_failures) <= 4)
		umd_logf("umd async: FAILED to signal kernel fence to %u (hr=%x)", v, (ULONG64)(ULONG)hr);
	return FALSE;
}

static void release_slot_sync(struct umd_async_sync *ss)
{
	UINT i;

	for (i = 0; i < ss->read_count; i++)
		umd_surfsync_read_end(ss->reads[i]);
	for (i = 0; i < ss->write_count; i++)
		umd_surfsync_write_end(ss->writes[i]);
	ss->read_count = 0;
	ss->write_count = 0;
}

static BOOL stopped(struct umd_async *a)
{
	return InterlockedCompareExchange(&a->stop, 0, 0) != 0;
}

static void complete(struct umd_async *a)
{
	UINT64 signalled = 0;

	InterlockedExchange(&a->trial_ok, kernel_signal(a, 0));
	SetEvent(a->ready);
	if (!InterlockedCompareExchange(&a->trial_ok, 0, 0))
		return;
	SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
	for (;;) {
		UINT64 issued = (UINT64)InterlockedCompareExchange64(&a->issued, 0, 0);
		UINT64 next;
		DWORD r;

		if (signalled >= issued) {
			if (stopped(a))
				return;
			WaitForSingleObject(a->wake, INFINITE);
			continue;
		}
		next = signalled + 1;
		HANDLE either[2] = { a->slot_ev[next & (UMD_ASYNC_SLOTS - 1)], a->quit };
		r = WaitForMultipleObjects(2, either, FALSE, UMD_ASYNC_TIMEOUT_MS);
		if (r == WAIT_OBJECT_0 + 1)
			return;	// the close lets go of what is left
		if (r != WAIT_OBJECT_0) {
			InterlockedIncrement(&a->timeouts);
			umd_logf("umd async: frame %u timed out after 10 s", next);
		}
		while (next < issued &&
		       WaitForSingleObject(a->slot_ev[(next + 1) & (UMD_ASYNC_SLOTS - 1)], 0) == WAIT_OBJECT_0)
			next++;
		for (UINT64 s = signalled + 1; s <= next; s++)
			release_slot_sync(&a->slot_sync[s & (UMD_ASYNC_SLOTS - 1)]);
		while (!kernel_signal(a, next)) {
			if (stopped(a))
				return;
			WaitForSingleObject(a->wake, 1);
		}
		signalled = next;
		InterlockedExchange64(&a->signalled, (LONG64)signalled);
		SetEvent(a->room);
	}
}

static void drop(struct umd_async *a)
{
	UINT i;

	if (InterlockedDecrement(&a->refs))
		return;
	far_close(a);
	for (i = 0; i < UMD_ASYNC_SLOTS; i++) {
		release_slot_sync(&a->slot_sync[i]);
		if (a->slot_ev[i])
			CloseHandle(a->slot_ev[i]);
	}
	if (a->thread)
		CloseHandle(a->thread);
	if (a->wake)
		CloseHandle(a->wake);
	if (a->room)
		CloseHandle(a->room);
	if (a->ready)
		CloseHandle(a->ready);
	if (a->quit)
		CloseHandle(a->quit);
	if (a->ended)
		CloseHandle(a->ended);
	umd_free(a);
}

// The DLL can be let go as soon as the close returns, so the completer holds
// it and lets go of it with its last step.
static DWORD WINAPI completer(void *arg)
{
	struct umd_async *a = arg;
	HMODULE module = a->module;

	complete(a);
	SetEvent(a->ended);
	drop(a);
	FreeLibraryAndExitThread(module, 0);
}

// Tells the completer to stop and gives it some time. Its own event counts, as
// no thread can end under the loader's lock, and the thread does, as the end of
// the process stops it anywhere. TRUE: it touches nothing any more.
static BOOL end(struct umd_async *a, DWORD ms)
{
	HANDLE either[2] = { a->ended, a->thread };

	InterlockedExchange(&a->stop, 1);
	SetEvent(a->quit);
	SetEvent(a->wake);
	if (WaitForMultipleObjects(2, either, FALSE, ms) == WAIT_TIMEOUT)
		return FALSE;
	// Nearly always it is gone at once: then nobody is left behind.
	WaitForSingleObject(a->thread, UMD_ASYNC_GONE_MS);
	return TRUE;
}

// The device's side goes. A completer that still runs finds the door shut and
// goes on with what it holds itself.
static void leave(UMD_DEVICE *dev, struct umd_async *a)
{
	D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT d = { a->kfence };
	BOOL inside = InterlockedOr(&a->door, DOOR_SHUT) & DOOR_INSIDE;

	// In the runtime's callback it uses the fence: that goes with the device.
	if (inside)
		umd_logf("umd async: a callback of the runtime's is still under way");
	else if (a->kfence)
		dev->kt->pfnDestroySynchronizationObjectCb(dev->runtime.handle, &d);
	if (a->ctx3)
		ID3D11DeviceContext3_Release(a->ctx3);
	drop(a);
}

void umd_async_start(UMD_DEVICE *dev)
{
	const D3DDDI_DEVICECALLBACKS *kt;
	D3DDDICB_CREATESYNCHRONIZATIONOBJECT2 so;
	struct umd_async *a;
	HRESULT hr;
	BOOL shared;
	UINT i;

	if (!async_enabled() || !dev || !dev->inner || !dev->context_inner || !dev->context)
		return;
	// Not with the window bridges of umd_blt.c, which read the frame back
	// after PresentCb and so need it finished by then.
	shared = !env_is("RUXNUMD_D3D11_ASYNC_BLT", '0') && !env_is("RUXNUMD_BLT_WINDOW", '1') &&
		 !env_is("RUXNUMD_GPU_WINDOW", '1');
	kt = dev->kt;
	if (!kt || !kt->pfnCreateSynchronizationObject2Cb || !kt->pfnSignalSynchronizationObjectFromCpuCb ||
	    !kt->pfnWaitForSynchronizationObjectFromGpuCb || !kt->pfnDestroySynchronizationObjectCb)
		return;
	a = umd_alloc(sizeof(*a));
	if (!a)
		return;
	umd_zero(a, sizeof(*a));
	a->refs = 1;
	a->signal = kt->pfnSignalSynchronizationObjectFromCpuCb;
	a->runtime = dev->runtime.handle;

	hr = ID3D11DeviceContext1_QueryInterface(dev->context_inner, &IID_ID3D11DeviceContext3, (void **)&a->ctx3);
	if (SUCCEEDED(hr)) {
		umd_zero(&so, sizeof(so));
		so.Info.Type = D3DDDI_MONITORED_FENCE;
		so.Info.MonitoredFence.InitialFenceValue = 0;
		so.Info.Flags.Shared = shared;
		so.Info.Flags.NtSecuritySharing = shared;
		hr = kt->pfnCreateSynchronizationObject2Cb(dev->runtime.handle, &so);
		if (FAILED(hr) && shared) {
			// Flips do not need the fence shared.
			shared = FALSE;
			so.Info.Flags.Shared = so.Info.Flags.NtSecuritySharing = 0;
			hr = kt->pfnCreateSynchronizationObject2Cb(dev->runtime.handle, &so);
		}
		if (SUCCEEDED(hr)) {
			a->kfence = so.hSyncObject;
			a->fence_value = so.Info.MonitoredFence.FenceValueCPUVirtualAddress;
		}
	}
	if (shared && a->kfence)
		shared = far_open(a);
	for (i = 0; i < UMD_ASYNC_SLOTS; i++) {
		a->slot_ev[i] = CreateEventW(NULL, FALSE, FALSE, NULL);
		if (!a->slot_ev[i])
			hr = E_FAIL;
	}
	a->wake = CreateEventW(NULL, FALSE, FALSE, NULL);
	a->room = CreateEventW(NULL, FALSE, FALSE, NULL);
	a->ready = CreateEventW(NULL, TRUE, FALSE, NULL);
	a->quit = CreateEventW(NULL, TRUE, FALSE, NULL);
	a->ended = CreateEventW(NULL, TRUE, FALSE, NULL);
	if (FAILED(hr) || !a->ctx3 || !a->kfence || !a->wake || !a->room || !a->ready || !a->quit || !a->ended) {
		umd_logf("umd async: init failed (hr=%x); present will wait synchronously", (ULONG64)(ULONG)hr);
		leave(dev, a);
		return;
	}
	if (GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, (LPCWSTR)(ULONG_PTR)completer, &a->module)) {
		a->refs = 2;
		a->thread = CreateThread(NULL, 0, completer, a, 0, NULL);
		if (!a->thread) {
			a->refs = 1;
			FreeLibrary(a->module);
		}
	}
	if (!a->thread || WaitForSingleObject(a->ready, UMD_ASYNC_TIMEOUT_MS) != WAIT_OBJECT_0 ||
	    !InterlockedCompareExchange(&a->trial_ok, 0, 0)) {
		umd_logf("umd async: completer trial failed; present will wait synchronously");
		if (a->thread)
			end(a, 0);
		// In the runtime's callback it may wait for a lock that the runtime
		// holds until the device is made: then the close waits for it.
		if (InterlockedOr(&a->door, DOOR_SHUT) & DOOR_INSIDE)
			dev->async_late = a;
		else
			leave(dev, a);
		return;
	}
	// The trial signalled the fence to 1. Blt presents rely on the second
	// device, so they take this path only if the fence shows that signal.
	for (i = 0; shared && a->far_fence && a->fence_value && *a->fence_value != 1 && i < 100; i++)
		Sleep(1);
	a->blt = shared && a->far_fence && a->fence_value && *a->fence_value == 1;
	dev->async = a;
	umd_logf("umd async: D3D11 present runs on the GPU timeline (Flush1, bound %u)",
		 (ULONG64)UMD_ASYNC_MOST_FRAMES);
	umd_logf("umd async: blt presents on the GPU timeline too: %u", (ULONG64)a->blt);
}

// Whether a blt present may be ordered on the GPU like a flip.
BOOL umd_async_blt(UMD_DEVICE *dev)
{
	return dev && dev->async && dev->async->blt;
}

BOOL umd_async_wait_idle(UMD_DEVICE *dev)
{
	struct umd_async *a = dev ? dev->async : NULL;
	HANDLE ev;

	if (!a)
		return FALSE;
	ev = CreateEventW(NULL, FALSE, FALSE, NULL);
	if (!ev)
		return FALSE;
	umd_lock(dev);
	ID3D11DeviceContext3_Flush1(a->ctx3, D3D11_CONTEXT_TYPE_ALL, ev);
	umd_unlock(dev);
	DWORD result = WaitForSingleObject(ev, UMD_ASYNC_TIMEOUT_MS);
	CloseHandle(ev);
	return result == WAIT_OBJECT_0;
}

BOOL umd_async_order_present(UMD_DEVICE *dev)
{
	static volatile LONG said;
	struct umd_async *a = dev ? dev->async : NULL;
	D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU w;
	UINT64 v, kernel_value;
	HANDLE ev;
	HRESULT hr;

	if (!a)
		return FALSE;
	while (a->seq >= UMD_ASYNC_MOST_FRAMES &&
	       (UINT64)InterlockedCompareExchange64(&a->signalled, 0, 0) < a->seq - UMD_ASYNC_MOST_FRAMES + 1) {
		if (WaitForSingleObject(a->room, UMD_ASYNC_TIMEOUT_MS) != WAIT_OBJECT_0)
			break;
		a->bound_waits++;
	}
	v = a->seq + 1;
	ev = a->slot_ev[v & (UMD_ASYNC_SLOTS - 1)];
	{
		struct umd_async_sync *ss = &a->slot_sync[v & (UMD_ASYNC_SLOTS - 1)];

		umd_lock(dev);
		ss->read_count = dev->sync_read_count;
		if (ss->read_count)
			umd_copy(ss->reads, dev->sync_reads, ss->read_count * sizeof(ss->reads[0]));
		ss->write_count = dev->sync_write_count;
		if (ss->write_count)
			umd_copy(ss->writes, dev->sync_writes, ss->write_count * sizeof(ss->writes[0]));
		dev->sync_read_count = 0;
		dev->sync_write_count = 0;
		ResetEvent(ev);
		ID3D11DeviceContext3_Flush1(a->ctx3, D3D11_CONTEXT_TYPE_ALL, ev);
		umd_unlock(dev);
	}

	kernel_value = v + 1;
	umd_zero(&w, sizeof(w));
	w.hContext = dev->context;
	w.ObjectCount = 1;
	w.ObjectHandleArray = &a->kfence;
	w.MonitoredFenceValueArray = &kernel_value;
	hr = dev->kt->pfnWaitForSynchronizationObjectFromGpuCb(dev->runtime.handle, &w);
	if (FAILED(hr)) {
		if (!InterlockedExchange(&said, 1))
			umd_logf("umd async: FAILED to order present (hr=%x); waited instead", (ULONG64)(ULONG)hr);
		WaitForSingleObject(ev, UMD_ASYNC_TIMEOUT_MS);
		release_slot_sync(&a->slot_sync[v & (UMD_ASYNC_SLOTS - 1)]);
		return TRUE;
	}
	a->seq = v;
	InterlockedExchange64(&a->issued, (LONG64)v);
	SetEvent(a->wake);
	a->marks++;
	return TRUE;
}

void umd_async_stop(UMD_DEVICE *dev)
{
	struct umd_async *a = dev ? dev->async : NULL;
	BOOL dead, ended;

	if (!a) {
		// What the runtime's callback uses goes with the device.
		a = dev ? dev->async_late : NULL;
		if (!a)
			return;
		dev->async_late = NULL;
		if (!end(a, UMD_ASYNC_STOP_MS))
			umd_logf("umd async: the completer given up at the start does not end; left to itself");
		leave(dev, a);
		return;
	}
	// First the completer: Windows may hold its lock on the device now, and a
	// frame that came to an end would take the completer into it.
	dead = WaitForSingleObject(a->thread, 0) == WAIT_OBJECT_0;
	ended = end(a, UMD_ASYNC_STOP_MS);
	if (!ended)
		umd_logf("umd async: the completer does not end; left to itself");
	// Did the end of the process stop it, others may be gone, too: no waiting.
	if (!dead)
		umd_async_wait_idle(dev);
	dev->async = NULL;
	if (ended && a->signalled < a->issued) {
		// What it left, whether or not the GPU got there in time.
		for (UINT i = 0; i < UMD_ASYNC_SLOTS; i++)
			release_slot_sync(&a->slot_sync[i]);
		kernel_signal(a, (UINT64)a->issued);
	}
	umd_logf("umd async: ends: %u presents, %u bound waits, %u timeouts, %u failed signals",
		 (ULONG64)a->marks, (ULONG64)a->bound_waits, (ULONG64)a->timeouts, (ULONG64)a->signal_failures);
	umd_surfsync_log_stats("d3d11");
	leave(dev, a);
}
