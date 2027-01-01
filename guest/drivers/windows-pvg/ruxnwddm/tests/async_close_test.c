// SPDX-License-Identifier: MIT
// A Direct3D 11 device that closes while its completer is held up: runs
// umd_async.c itself, with the device freed right after umd_async_stop.
// Built and run by async-close.sh, under the address sanitizer.
#include "fake_umd11.h"
#include <setjmp.h>
#include <signal.h>
#include "umd_async.inc"

struct object { BOOL set, manual; int refs; DWORD (*run)(void *); void *arg; };
static pthread_mutex_t objects_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t objects_moved = PTHREAD_COND_INITIALIZER;
static atomic_int threads, objects, fences, contexts, held_reads;
static _Atomic DWORD thread_delay, callback_ms, log_ms, far_ms, destroy_ms, last_ms;	// what holds whom up
static atomic_int module_refs, unmapped;	// the DLL, and code of it run without it
static pthread_mutex_t runtime_lock = PTHREAD_MUTEX_INITIALIZER;	// held in calls into the driver
static atomic_bool locked_calls;
static __thread jmp_buf *exit_to;
static __thread bool in_dll;
static atomic_bool dead, gpu_open, no_second_device, log_out;
static atomic_bool until_close;	// the runtime's callback does not end before the close begins
static bool keep_runtime;
static UINT64 fence;
static HANDLE pending[16];
static unsigned pending_count;

static void put(struct object *o)
{
	if (!--o->refs) {
		free(o);
		objects--;
	}
}
HANDLE CreateEventW(void *s, BOOL manual, BOOL set, const void *n)
{
	struct object *o = calloc(1, sizeof(*o));

	(void)s, (void)n;
	o->manual = manual, o->set = set, o->refs = 1;
	objects++;
	return o;
}
static BOOL raise_event(HANDLE h, BOOL set)
{
	pthread_mutex_lock(&objects_lock);
	((struct object *)h)->set = set;
	pthread_cond_broadcast(&objects_moved);
	pthread_mutex_unlock(&objects_lock);
	return TRUE;
}
BOOL SetEvent(HANDLE h)
{
	raise_event(h, TRUE);
	// The completer can be stopped behind any of its steps.
	if (in_dll) {
		Sleep(last_ms);
		unmapped += module_refs < 1;
	}
	return TRUE;
}
BOOL GetModuleHandleExW(DWORD flags, LPCWSTR address, HMODULE *out)
{
	(void)flags, (void)address;
	module_refs++;
	*out = &module_refs;
	return TRUE;
}
BOOL FreeLibrary(HMODULE m) { (void)m; module_refs--; return TRUE; }
_Noreturn void FreeLibraryAndExitThread(HMODULE m, DWORD code)
{
	(void)code;
	in_dll = false;
	FreeLibrary(m);
	longjmp(*exit_to, 1);
}
BOOL ResetEvent(HANDLE h) { return raise_event(h, FALSE); }
void CloseHandle(HANDLE h)
{
	pthread_mutex_lock(&objects_lock);
	put(h);
	pthread_mutex_unlock(&objects_lock);
}
static void *thread_main(void *arg)
{
	struct object *o = arg;
	jmp_buf out;

	exit_to = &out;
	Sleep(thread_delay);
	unmapped += module_refs < 1;
	in_dll = true;
	if (!setjmp(out)) {
		o->run(o->arg);
		unmapped += module_refs < 1;
	}
	in_dll = false;
	SetEvent(o);
	CloseHandle(o);
	threads--;
	return NULL;
}
HANDLE CreateThread(void *s, size_t stack, DWORD (*run)(void *), void *arg, DWORD flags, DWORD *id)
{
	struct object *o = CreateEventW(NULL, TRUE, FALSE, NULL);
	pthread_t t;

	(void)s, (void)stack, (void)flags, (void)id;
	o->run = run, o->arg = arg, o->refs = 2;
	threads++;
	pthread_create(&t, NULL, thread_main, o);
	pthread_detach(t);
	return o;
}
DWORD WaitForMultipleObjects(DWORD count, const HANDLE *h, BOOL all, DWORD ms)
{
	struct object *o[4];
	struct timespec end;
	DWORD r = WAIT_TIMEOUT;

	(void)all;
	clock_gettime(CLOCK_REALTIME, &end);
	uint64_t ns = end.tv_nsec + (uint64_t)ms * 1000000 / SCALE;
	end.tv_sec += ns / 1000000000, end.tv_nsec = ns % 1000000000;
	pthread_mutex_lock(&objects_lock);
	// As the kernel does, hold what is waited for.
	for (DWORD i = 0; i < count; i++)
		(o[i] = h[i])->refs++;
	for (int late = 0; r == WAIT_TIMEOUT;) {
		for (DWORD i = 0; i < count && r == WAIT_TIMEOUT; i++)
			if (o[i]->set)
				o[i]->set = o[i]->manual, r = WAIT_OBJECT_0 + i;
		if (late || r != WAIT_TIMEOUT)
			break;
		late = ms == INFINITE ? pthread_cond_wait(&objects_moved, &objects_lock)
				      : pthread_cond_timedwait(&objects_moved, &objects_lock, &end);
	}
	for (DWORD i = 0; i < count; i++)
		put(o[i]);
	pthread_mutex_unlock(&objects_lock);
	return r;
}
DWORD GetEnvironmentVariableA(const char *n, char *b, DWORD s) { (void)n, (void)b, (void)s; return 0; }

NTSTATUS D3DKMTEnumAdapters2(D3DKMT_ENUMADAPTERS2 *e) { e->NumAdapters = 1; e->pAdapters[0].hAdapter = 7; return 0; }
NTSTATUS D3DKMTEscape(const D3DKMT_ESCAPE *e)
{
	((struct ruxnwddm_escape_blt_dest *)e->pPrivateDriverData)->header.status = 0;
	return 0;
}
NTSTATUS D3DKMTCloseAdapter(const D3DKMT_CLOSEADAPTER *c) { (void)c; return 0; }
NTSTATUS D3DKMTCreateDevice(D3DKMT_CREATEDEVICE *c) { c->hDevice = 8; return no_second_device ? -1 : 0; }
NTSTATUS D3DKMTDestroyDevice(const D3DKMT_DESTROYDEVICE *d) { (void)d; return 0; }
NTSTATUS D3DKMTShareObjects(UINT n, const D3DKMT_HANDLE *o, OBJECT_ATTRIBUTES *a, DWORD access, HANDLE *nt)
{
	(void)n, (void)o, (void)a, (void)access;
	*nt = CreateEventW(NULL, FALSE, FALSE, NULL);
	return 0;
}
NTSTATUS D3DKMTOpenSyncObjectFromNtHandle2(D3DKMT_OPENSYNCOBJECTFROMNTHANDLE2 *o) { o->hSyncObject = 9; return 0; }
NTSTATUS D3DKMTDestroySynchronizationObject(const D3DKMT_DESTROYSYNCHRONIZATIONOBJECT *d) { (void)d; return 0; }
NTSTATUS D3DKMTSignalSynchronizationObjectFromCpu(const D3DKMT_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *s)
{
	if (in_dll)
		Sleep(far_ms);
	__atomic_store_n(&fence, s->FenceValueArray[0], __ATOMIC_SEQ_CST);
	return 0;
}

// The runtime's side reads its own device, which goes with ours.
static HRESULT create_sync(HANDLE d, D3DDDICB_CREATESYNCHRONIZATIONOBJECT2 *so)
{
	(void)d;
	fences++;
	fence = 0;
	so->hSyncObject = 1;
	so->Info.MonitoredFence.FenceValueCPUVirtualAddress = &fence;
	return S_OK;
}
static HRESULT cpu_signal(HANDLE d, const D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *s)
{
	while (in_dll && until_close)
		Sleep(10);
	if (in_dll)
		Sleep(callback_ms);
	if (in_dll && locked_calls) {
		pthread_mutex_lock(&runtime_lock);
		pthread_mutex_unlock(&runtime_lock);
	}
	while (dead)
		sleep(1);
	__atomic_store_n(&fence, s->FenceValueArray[0], __ATOMIC_SEQ_CST);
	return *(volatile int *)d ? S_OK : E_FAIL;
}
static HRESULT gpu_wait(HANDLE d, const D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU *w) { (void)d, (void)w; return S_OK; }
static HRESULT destroy_sync(HANDLE d, const D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT *o) { (void)d, (void)o; Sleep(destroy_ms); fences--; return S_OK; }

HRESULT ID3D11DeviceContext1_QueryInterface(ID3D11DeviceContext1 *c, const int *iid, void **out)
{
	(void)iid;
	contexts++;
	*out = c;
	return S_OK;
}
void ID3D11DeviceContext3_Release(ID3D11DeviceContext3 *c) { (void)c; contexts--; }
void ID3D11DeviceContext3_Flush1(ID3D11DeviceContext3 *c, int type, HANDLE event)
{
	(void)c, (void)type;
	if (gpu_open) {
		SetEvent(event);
		return;
	}
	pthread_mutex_lock(&objects_lock);
	((struct object *)event)->refs++;
	pending[pending_count++] = event;
	pthread_mutex_unlock(&objects_lock);
}
static void gpu_finish(void)
{
	gpu_open = true;
	for (unsigned i = 0; i < pending_count; i++) {
		SetEvent(pending[i]);
		CloseHandle(pending[i]);
	}
	pending_count = 0;
}
void umd_logf(const char *format, ...)
{
	Sleep(log_ms);
	if (log_out)
		printf("    %s\n", format);
}
void umd_surfsync_read_end(ULONG64 token) { (void)token; held_reads--; }
void umd_surfsync_write_end(ULONG64 token) { (void)token; }
void umd_surfsync_log_stats(const char *who) { (void)who; }

static double now(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return (t.tv_sec + t.tv_nsec / 1e9) * SCALE;
}

static UMD_DEVICE *open_device(void)
{
	static const D3DDDI_DEVICECALLBACKS kt = { create_sync, cpu_signal, gpu_wait, destroy_sync };
	UMD_DEVICE *dev = calloc(1, sizeof(*dev));

	// The callbacks and the runtime's device go with the device, too.
	dev->kt = memcpy(malloc(sizeof(kt)), &kt, sizeof(kt));
	dev->runtime.handle = memcpy(malloc(sizeof(int)), &(int){ 1 }, sizeof(int));
	dev->inner = calloc(1, sizeof(*dev->inner));
	dev->context_inner = calloc(1, sizeof(*dev->context_inner));
	dev->context = dev;
	pthread_mutex_init(&dev->lock, NULL);
	module_refs++;
	pthread_mutex_lock(&runtime_lock);
	umd_async_start(dev);
	pthread_mutex_unlock(&runtime_lock);
	return dev;
}

static void present(UMD_DEVICE *dev)
{
	held_reads++;
	dev->sync_reads[0] = 1, dev->sync_read_count = 1;
	if (!umd_async_order_present(dev)) {
		// umd_present.c waits then, and lets go of the surfaces.
		dev->sync_read_count = 0;
		held_reads--;
	}
}

static double close_device(UMD_DEVICE *dev)
{
	double t = now();

	until_close = false;
	pthread_mutex_lock(&runtime_lock);
	umd_async_stop(dev);
	pthread_mutex_unlock(&runtime_lock);
	t = now() - t;
	free(dev->context_inner);
	free(dev->inner);
	if (!keep_runtime)
		free(dev->runtime.handle);
	free((void *)dev->kt);
	memset(dev, 0xdd, sizeof(*dev));
	free(dev);
	FreeLibrary(NULL);
	return t;
}

static int failed;

// most: the close may take so long. fences_left: such a fence goes with the runtime's device.
static void result(const char *what, double closed, double most, int fences_left)
{
	bool ok;

	gpu_finish();
	for (int i = 0; threads && i < 1000; i++)
		Sleep(200);
	ok = !threads && !objects && fences <= fences_left && !contexts && !held_reads && !unmapped && !module_refs &&
	     closed <= most;
	failed += !ok;
	printf("%s %s: closed in %.1f s, left: threads %d, handles %d, fences %d, contexts %d, surfaces %d, DLL %d; without DLL %d\n",
	       ok ? "ok  " : "FAIL", what, closed, threads, objects, fences, contexts, held_reads, module_refs, unmapped);
	fflush(stdout);
	objects = fences = contexts = held_reads = unmapped = module_refs = 0;
	thread_delay = callback_ms = log_ms = far_ms = destroy_ms = last_ms = 0;
	gpu_open = no_second_device = locked_calls = false;
}

static void ordinary(bool second, DWORD last, const char *what)
{
	UMD_DEVICE *dev;

	no_second_device = !second;
	gpu_open = true;
	dev = open_device();
	for (int i = 0; i < 20; i++)
		present(dev);
	last_ms = last;
	double t = close_device(dev);
	failed += fence != 21;
	result(what, t, 9, 0);
}

static void busy(bool second)
{
	// A shader build holds the GPU up, and each line of the log takes a while.
	no_second_device = !second;
	UMD_DEVICE *dev = open_device();
	log_ms = 300;
	for (int i = 0; i < 3; i++)
		present(dev);
	double t = close_device(dev);
	failed += fence != 4;	// Windows waits for no frame any more
	result(second ? "three frames wait, a second device signals" : "three frames wait for the GPU", t, 14, 0);
}

static void late(DWORD delay, bool second)
{
	char what[80];

	no_second_device = !second;
	thread_delay = delay;
	destroy_ms = 200;
	UMD_DEVICE *dev = open_device();
	present(dev);
	double t = close_device(dev);
	snprintf(what, sizeof(what), "the thread starts after %u ms%s", delay, second ? ", a second device" : "");
	result(what, t, 14, 0);
}

static void too_long(int s)
{
	static const char what[] = "FAIL the scene stands still\n";

	(void)s;
	(void)!write(1, what, sizeof(what) - 1);
	_exit(1);
}

int main(int argc, char **argv)
{
	int scene = argc > 1 ? atoi(argv[1]) : 0;
	UMD_DEVICE *dev;
	void *runtime;
	double t;

	log_out = getenv("SHOW_LOG") != NULL;
	signal(SIGALRM, too_long);
	alarm(20);
	switch (scene) {
	case 1:
		ordinary(false, 0, "an ordinary close");
		ordinary(true, 0, "an ordinary close, a second device signals");
		ordinary(false, 400, "the thread is slow in its last steps");
		ordinary(true, 400, "the same with a second device");
		break;
	case 2:
		busy(false);
		busy(true);
		break;
	case 3:
		// Windows starts no thread while a library loads.
		for (DWORD d = 7950; d <= 8100; d += 25)
			late(d, false);
		break;
	case 4:
		for (DWORD d = 7950; d <= 8100; d += 25)
			late(d, true);
		break;
	case 5:
		late(30000, false);
		late(30000, true);
		break;
	case 6:
		// The first signal takes longer than the device is made.
		no_second_device = true;
		callback_ms = 12000;
		dev = open_device();
		present(dev);
		Sleep(8000);
		t = close_device(dev);
		result("the first signal takes 12 s", t, 1, 0);
		break;
	case 7:
		// The runtime keeps its lock while it makes the device, and the
		// first signal needs it.
		no_second_device = true;
		locked_calls = true;
		dev = open_device();
		present(dev);
		Sleep(400);
		t = close_device(dev);
		result("the runtime's lock is held while the device is made", t, 1, 0);
		break;
	case 8:
		// The same while the device goes, with frames the GPU does not finish.
		no_second_device = true;
		dev = open_device();
		for (int i = 0; i < 3; i++)
			present(dev);
		locked_calls = true;
		t = close_device(dev);
		failed += fence != 4;
		result("the runtime's lock is held while the device goes", t, 14, 0);
		break;
	case 9:
		// The kernel does not answer the second device for a long time.
		gpu_open = true;
		dev = open_device();
		far_ms = 40000;
		present(dev);
		t = close_device(dev);
		result("a signal of the second device takes 40 s", t, 14, 0);
		break;
	case 10:
		// The end of the process stops the completer anywhere, and only
		// then a library lets go of its device.
		no_second_device = true;
		dev = open_device();
		gpu_open = true;
		dead = true;
		present(dev);
		Sleep(100);
		SetEvent(dev->async->thread);
		gpu_open = false;
		t = close_device(dev);
		failed += t > 5;
		printf("%s the process ends: closed in %.1f s\n", t > 5 ? "FAIL" : "ok  ", t);
		break;
	case 11:
		// Not to be cured here: the runtime's own callback is under way
		// when the device has to go. No longer than 0.4.6 waited, and the
		// driver's memory is not touched. The runtime's part stays until
		// its callback is over, as 0.4.6 left it to luck as well.
		no_second_device = true;
		gpu_open = true;
		dev = open_device();
		callback_ms = 40000;
		present(dev);
		keep_runtime = true;
		runtime = dev->runtime.handle;
		t = close_device(dev);
		result("a callback of the runtime takes 40 s", t, 14, 1);
		free(runtime);
		break;
	case 12:
		// Given up at the start while it is in the runtime's callback: the
		// device goes at once, and that callback still reads the runtime's.
		no_second_device = true;
		until_close = true;
		callback_ms = 400;
		dev = open_device();
		present(dev);
		t = close_device(dev);
		result("the first signal is under way when the device goes", t, 9, 0);
		// As in scene 11, the close waits for it no longer than that.
		no_second_device = true;
		until_close = true;
		callback_ms = 40000;
		dev = open_device();
		keep_runtime = true;
		runtime = dev->runtime.handle;
		t = close_device(dev);
		result("the first signal takes 40 s more", t, 14, 1);
		free(runtime);
		break;
	}
	return failed != 0;
}
