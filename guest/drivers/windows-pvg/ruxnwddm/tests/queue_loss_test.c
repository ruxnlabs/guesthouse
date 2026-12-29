// SPDX-License-Identifier: MIT
// The program's fence must never get its ordinary value for GPU work that is
// not done: not without the queue's completer, not when the queue goes, not
// when a wait fails. The driver's own queue code runs here against a small GPU,
// runtime and kernel scheduler (fake_umd12.h). From ruxnwddm, run as one line:
//   cc -std=gnu11 -Wall -Wextra -Werror -fsanitize=address,undefined -Itests -I. -include tests/fake_umd12.h
//      tests/queue_loss_test.c -o /tmp/queue-loss && /tmp/queue-loss
// and once more with -fsanitize=thread. BEFORE builds it for older sources.
#include <sys/wait.h>

#include "umd12_async.c"
#include "umd12_loss.c"
#include "umd12_cmdqueue.c"

pthread_mutex_t objects_lock = PTHREAD_MUTEX_INITIALIZER;
pthread_cond_t objects_moved = PTHREAD_COND_INITIALIZER;
static __thread BOOL drivers_own;	// a thread the driver made
static _Atomic DWORD thread_late;	// how long the next thread takes to start

HANDLE CreateEventW(void *security, BOOL manual, BOOL set, const void *name)
{
	struct object *o = calloc(1, sizeof(*o));

	(void)security, (void)name;
	o->manual = manual;
	o->set = set;
	return o;
}

BOOL SetEvent(HANDLE h)
{
	pthread_mutex_lock(&objects_lock);
	((struct object *)h)->set = TRUE;
	pthread_cond_broadcast(&objects_moved);
	pthread_mutex_unlock(&objects_lock);
	return TRUE;
}

// Never freed: a wait on a closed handle shows as a hang, not as a crash here.
void CloseHandle(HANDLE h) { (void)h; }

static void *thread_main(void *arg)
{
	struct object *o = arg;

	drivers_own = TRUE;
	Sleep(thread_late);
	o->run(o->arg);
	SetEvent(o);
	return NULL;
}

HANDLE CreateThread(void *security, SIZE_T stack, DWORD (*run)(void *), void *arg, DWORD flags, DWORD *id)
{
	struct object *o = CreateEventW(NULL, TRUE, FALSE, NULL);

	(void)security, (void)stack, (void)flags, (void)id;
	o->run = run;
	o->arg = arg;
	pthread_create(&o->thread, NULL, thread_main, o);
	pthread_detach(o->thread);
	return o;
}

DWORD WaitForMultipleObjects(DWORD count, const HANDLE *h, BOOL all, DWORD ms)
{
	struct timespec end;
	DWORD r = WAIT_TIMEOUT;

	(void)all;
	clock_gettime(CLOCK_REALTIME, &end);
	uint64_t ns = end.tv_nsec + (uint64_t)ms * 1000000 / SCALE;
	end.tv_sec += ns / 1000000000;
	end.tv_nsec = ns % 1000000000;
	pthread_mutex_lock(&objects_lock);
	for (int late = 0;;) {
		for (DWORD i = 0; i < count; i++) {
			struct object *o = h[i];

			if (o->set) {
				o->set = o->manual;
				r = WAIT_OBJECT_0 + i;
				goto out;
			}
		}
		if (late)
			break;
		late = ms == INFINITE ? pthread_cond_wait(&objects_moved, &objects_lock)
				      : pthread_cond_timedwait(&objects_moved, &objects_lock, &end);
	}
out:
	pthread_mutex_unlock(&objects_lock);
	return r;
}

// The GPU: work is done when the test says so. Then the inner fences move.
static pthread_mutex_t gpu_lock = PTHREAD_MUTEX_INITIALIZER;
static _Atomic unsigned handed_over, done_work, signals_failing, events_failing;
static _Atomic DWORD fence_takes;	// to read it, for a thread of the driver's own
static struct { ID3D12Fence *fence; UINT64 value; unsigned after; } inner_signals[256];
static unsigned inner_count;
static _Atomic BOOL gives_up;		// the inner queue, while it encodes
static _Atomic BOOL gpu_is_lost;

static void gpu_run(void)
{
	for (unsigned i = 0; i < inner_count; i++) {
		ID3D12Fence *f = inner_signals[i].fence;

		if (!f || inner_signals[i].after > done_work)
			continue;
		inner_signals[i].fence = NULL;
		__atomic_store_n(&f->value, inner_signals[i].value, __ATOMIC_SEQ_CST);
		for (unsigned k = 0; k < f->count; k++)
			if (f->asked[k].event && f->asked[k].at <= f->value) {
				SetEvent(f->asked[k].event);
				f->asked[k].event = NULL;
			}
	}
}

UINT64 ID3D12Fence_GetCompletedValue(ID3D12Fence *f)
{
	if (drivers_own && fence_takes)
		Sleep(fence_takes);
	return __atomic_load_n(&f->value, __ATOMIC_SEQ_CST);
}

HRESULT ID3D12Fence_SetEventOnCompletion(ID3D12Fence *f, UINT64 value, HANDLE event)
{
	if (events_failing)
		return E_FAIL;
	pthread_mutex_lock(&gpu_lock);
	if (f->value >= value)
		SetEvent(event);
	else
		f->asked[f->count].at = value, f->asked[f->count++].event = event;
	pthread_mutex_unlock(&gpu_lock);
	return S_OK;
}

HRESULT ID3D12CommandQueue_Signal(ID3D12CommandQueue *q, ID3D12Fence *f, UINT64 value)
{
	(void)q;
	if (signals_failing)
		return E_FAIL;
	pthread_mutex_lock(&gpu_lock);
	inner_signals[inner_count].fence = f;
	inner_signals[inner_count].value = value;
	inner_signals[inner_count++].after = handed_over;
	gpu_run();
	pthread_mutex_unlock(&gpu_lock);
	return S_OK;
}

void ID3D12CommandQueue_ExecuteCommandLists(ID3D12CommandQueue *q, UINT n, ID3D12CommandList **lists)
{
	(void)q, (void)n, (void)lists;
	handed_over++;
	if (gives_up)
		gpu_is_lost = TRUE;
}

static void gpu_finish(void)
{
	pthread_mutex_lock(&gpu_lock);
	done_work = handed_over;
	gpu_run();
	pthread_mutex_unlock(&gpu_lock);
}

// The kernel: a context runs its packets in order, waits and the program's
// signals. A signal that passes before the GPU is done is the fault.
struct context { struct { BOOL wait; UINT fence; UINT64 value; unsigned after; } packets[256]; unsigned head, count; };
static pthread_mutex_t kernel_lock = PTHREAD_MUTEX_INITIALIZER;
static _Atomic UINT64 kernel_fences[64], app_fence;
static _Atomic unsigned kernel_fence_count, faults, told, on_own_thread;
static _Atomic DWORD error_takes, back_again;
static _Atomic BOOL app_removed, raises = TRUE, os_removed;
static HANDLE app_event;

static void kernel_run(struct context *c)
{
	for (; c->head < c->count; c->head++) {
		if (c->packets[c->head].wait) {
			if (kernel_fences[c->packets[c->head].fence] < c->packets[c->head].value)
				return;
		} else if (!app_removed) {
			faults += done_work < c->packets[c->head].after;
			app_fence = c->packets[c->head].value;
			SetEvent(app_event);
		}
	}
}

static struct context context;

static HRESULT create_sync(HANDLE d, D3DDDICB_CREATESYNCHRONIZATIONOBJECT2 *so)
{
	(void)d;
	so->hSyncObject = ++kernel_fence_count;
	so->Info.MonitoredFence.FenceValueCPUVirtualAddress = (void *)&kernel_fences[so->hSyncObject];
	return S_OK;
}

static HRESULT cpu_signal(HANDLE d, const D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMCPU *s)
{
	(void)d;
	if (os_removed)
		return D3DDDIERR_DEVICEREMOVED;
	pthread_mutex_lock(&kernel_lock);
	kernel_fences[s->ObjectHandleArray[0]] = s->FenceValueArray[0];
	kernel_run(&context);
	pthread_mutex_unlock(&kernel_lock);
	return S_OK;
}

static HRESULT gpu_wait(HANDLE d, const D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU *w)
{
	(void)d;
	pthread_mutex_lock(&kernel_lock);
	context.packets[context.count].wait = TRUE;
	context.packets[context.count].fence = w->ObjectHandleArray[0];
	context.packets[context.count++].value = w->MonitoredFenceValueArray[0];
	kernel_run(&context);
	pthread_mutex_unlock(&kernel_lock);
	return S_OK;
}

static HRESULT destroy_sync(HANDLE d, const D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT *o)
{
	(void)d, (void)o;
	return S_OK;
}

// The program's own Signal, which the runtime puts into the context.
static void app_signal(UINT64 value)
{
	pthread_mutex_lock(&kernel_lock);
	context.packets[context.count].value = value;
	context.packets[context.count++].after = handed_over;
	kernel_run(&context);
	pthread_mutex_unlock(&kernel_lock);
}

// pfnSetErrorCb: the runtime removes the device.
HRESULT umd12_error(UMD12_DEVICE *dev, HRESULT hr, const char *what)
{
	(void)what;
	Sleep(error_takes);
	if (back_again) {	// the runtime calls the driver while it is told
		ULONGLONG start = GetTickCount64();

		umd12_report_loss(dev);
		back_again = (DWORD)(GetTickCount64() - start) + 1;
	}
	pthread_mutex_lock(&kernel_lock);
	told++;
	on_own_thread += drivers_own;
	app_removed = TRUE;
	app_fence = ~0ull;
	for (unsigned i = 0; raises && i < ARRAYSIZE(kernel_fences); i++)
		kernel_fences[i] = ~0ull;
	kernel_run(&context);
	pthread_mutex_unlock(&kernel_lock);
	SetEvent(app_event);
	return hr;
}

BOOL umd12_async_on = TRUE;
static _Atomic BOOL process_ending;
BOOL umd_process_ending(void) { return process_ending; }

BOOL umd12_inner_gpu_lost(UMD12_DEVICE *dev)
{
	if (gpu_is_lost)
#ifdef BEFORE
		dev->removed = TRUE;
#else
		umd12_set_removed(dev);
#endif
	return gpu_is_lost;
}

static UMD12_DEVICE *dev;
static UMD12_COMMAND_QUEUE *q;
static UMD12_COMMAND_LIST list;
static ID3D12CommandList inner_list;
static BOOL left;	// the kernel context was left alone

static void create(void)
{
	static const D3DDDI_DEVICECALLBACKS kt = { create_sync, cpu_signal, gpu_wait, destroy_sync };

	dev = calloc(1, sizeof(*dev));
	dev->kt = &kt;
	q = calloc(1, sizeof(*q));
	q->dev = dev;
	q->inner = calloc(1, sizeof(*q->inner));
	q->internal_fence = calloc(1, sizeof(*q->internal_fence));
	q->internal_event = CreateEventW(NULL, FALSE, FALSE, NULL);
	q->kernel_ctx = &context;
	app_event = CreateEventW(NULL, FALSE, FALSE, NULL);
	list.inner = &inner_list;
	umd12_async_queue_start(q);
	assert(!q->async == !umd12_async_on || thread_late);
}

static void execute(void)
{
	D3D12DDI_HCOMMANDLIST l = { &list };

	q_execute12((D3D12DDI_HCOMMANDQUEUE){ q }, 1, &l);
}

// As destroy_queue12 and the device after it. All memory goes.
static void destroy(void)
{
#ifdef BEFORE
	umd12_queue_drain(q);
	umd12_q_write_release_all(q);
	umd12_async_queue_stop(q);
#else
	umd12_queue_end(q);
#endif
	left = !q->kernel_ctx;
	free(q->internal_fence);
	free(q->inner);
	free(q);
	Sleep(3000);	// for a thread that should have ended
	free(dev);
}

static void *lose_later(void *unused) { Sleep(3000); gpu_is_lost = TRUE; return unused; }
static void *finish_later(void *unused) { Sleep(15000); gpu_finish(); return unused; }
static void later(void *(*f)(void *)) { pthread_t t; pthread_create(&t, NULL, f, NULL); pthread_detach(t); }

static BOOL finished_work(void)
{
	create();
	execute();
	app_signal(1);
	BOOL early = app_fence != 0;
	gpu_finish();
	BOOL woke = WaitForSingleObject(app_event, 5000) == WAIT_OBJECT_0;
	destroy();
	return !early && woke && app_fence == 1 && !told && !left;
}

static BOOL program_waits(void)
{
	create();
	execute();
	app_signal(1);
	later(lose_later);
	BOOL woke = WaitForSingleObject(app_event, 20000) == WAIT_OBJECT_0;
	destroy();
	return woke && app_fence == ~0ull && told == 1 && on_own_thread == 1 && !left;
}

// The inner queue gives the device up within the call, as for a ray tracing
// kernel that cannot be made. The call itself must tell: the program may do
// nothing after it but wait.
static BOOL gives_up_in_the_call(void)
{
	gives_up = TRUE;
	create();
	execute();
	BOOL at_once = told == 1;
	app_signal(1);
	return at_once && WaitForSingleObject(app_event, 5000) == WAIT_OBJECT_0 && app_fence == ~0ull && told == 1;
}

static BOOL drain_mode(void)
{
	umd12_async_on = FALSE;
	create();
	later(lose_later);
	execute();
	app_signal(1);
	destroy();
	return app_fence == ~0ull && told == 1;
}

static BOOL goes_before_the_report(void)
{
	create();
	execute();
	app_signal(1);
	gpu_is_lost = TRUE;
	destroy();
	return app_fence == ~0ull && told == 1 && !left;
}

// Should Windows not raise the driver's fence, nobody else does.
static BOOL fence_stays_down(void)
{
	raises = FALSE;
	create();
	execute();
	app_signal(1);
	gpu_is_lost = TRUE;
	destroy();
	return app_fence == ~0ull && told == 1 && left;
}

static BOOL inner_signal_fails(void)
{
	umd12_async_on = FALSE;
	create();
	signals_failing = 1;
	execute();
	app_signal(1);
	destroy();
	return app_fence == ~0ull && told == 1;
}

// 15 s of building a pipeline, and no event to wait with.
static BOOL slow_and_no_event(void)
{
	create();
	execute();
	app_signal(1);
	Sleep(1000);
	events_failing = 1;
	later(finish_later);
	destroy();
	return app_fence == 1 && !told && done_work == handed_over;
}

static BOOL windows_removes(void)
{
	create();
	execute();
	os_removed = TRUE;
	gpu_finish();
	Sleep(2000);
	unsigned before = handed_over;
	execute();
	return handed_over == before && dev->removed && told == 1;
}

static void *tells(void *unused) { umd12_queue_loss_report(dev); return unused; }

// Another thread is about to tell the runtime. This one must not go on first.
static BOOL two_tell(void)
{
	umd12_async_on = FALSE;
	error_takes = 500;
	create();
	gpu_is_lost = TRUE;
	later(tells);
	Sleep(100);
	execute();
	app_signal(1);
	return app_fence == ~0ull && told == 1;
}

// The runtime calls back into the driver from the report itself.
static BOOL told_and_back(void)
{
	umd12_async_on = FALSE;
	back_again = 1;
	create();
	gpu_is_lost = TRUE;
	execute();
	return told == 1 && back_again < 500;
}

// The completer is held up for longer than anyone would wait for it, as it was
// by a pipeline build that kept winemetal's lock.
static BOOL slow_completer(void)
{
	create();
	fence_takes = 9500;
	SetEvent(q->async->wake);
	Sleep(500);
	destroy();
	Sleep(30000);	// for the sanitizer to say what it found
	return !told && !left;
}

// Its thread starts only when the queue has been given up and is gone.
static BOOL late_completer(void)
{
	thread_late = 9000;
	create();
	BOOL drains = !q->async;
	umd12_queue_end(q);
	free(q->internal_fence);
	free(q->inner);
	free(q);
	free(dev);
	Sleep(4000);
	return drains;
}

// The program ends while the Mac builds a pipeline for minutes.
static BOOL process_ends(void)
{
	create();
	execute();
	app_signal(1);
	process_ending = TRUE;
	ULONGLONG start = GetTickCount64();

	umd12_queue_end(q);
	return GetTickCount64() - start < 1000 && !app_fence && !told;
}

int main(void)
{
	static const struct { const char *name; BOOL (*run)(void); } cases[] = {
		{ "work that ends", finished_work },
		{ "endless, the program only waits", program_waits },
		{ "given up within the call, the program only waits", gives_up_in_the_call },
		{ "endless, every submit drains", drain_mode },
		{ "endless, the queue goes before the report", goes_before_the_report },
		{ "endless, Windows leaves the driver's fence alone", fence_stays_down },
		{ "the inner fence cannot be signalled", inner_signal_fails },
		{ "15 s of work, waits fail, the queue goes", slow_and_no_event },
		{ "Windows removes the device by itself", windows_removes },
		{ "two threads tell the runtime", two_tell },
		{ "the runtime calls back while it is told", told_and_back },
		{ "the completer is held up, the queue goes", slow_completer },
		{ "the completer starts after the queue", late_completer },
		{ "the process ends during a build", process_ends },
	};
	int bad = 0;

	setvbuf(stdout, NULL, _IONBF, 0);
	for (unsigned i = 0; i < ARRAYSIZE(cases); i++) {
		int status;
		pid_t child = fork();

		if (!child) {
			alarm(10);
			BOOL ok = cases[i].run();

			ok = ok && !faults;
			printf("%s %s: fence %lld, told %u, ordinary value too early %u, on the driver's thread %u\n",
			       ok ? "ok  " : "FAIL", cases[i].name, (long long)app_fence, (unsigned)told, (unsigned)faults, (unsigned)on_own_thread);
			_exit(!ok);
		}
		waitpid(child, &status, 0);
		if (!WIFEXITED(status) || WEXITSTATUS(status) > 1)
			printf("FAIL %s: %s\n", cases[i].name, WIFSIGNALED(status) ? "stopped" : "memory fault");
		bad += status != 0;
	}
	printf("queue_loss_test: %s\n", bad ? "FAIL" : "PASS");
	return bad != 0;
}
