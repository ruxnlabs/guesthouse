// SPDX-License-Identifier: MIT
//
// winemetal.dll over ruxnpvg: the library DXMT's Direct3D side calls for
// Metal (winemetal.h), answered with ruxnpvg's task controls and pvg_wire's
// bytes, as pvgtri draws, instead of Wine's calls into macOS.
//
// This is the first slice, for one triangle: one device, buffers and 2D
// textures over buffer objects, the two shaders of the triangle, render
// pipelines, depth and stencil states, samplers, render and blit encoders,
// and a command buffer submitted and waited for at commit. translate.c
// writes the encoders' bytes. Every other function of winemetal.h is a stub
// (stubs.c, made by gen_stubs.py) that logs its name and fails.
//
// Shaders: DXMT's airconv, built for Windows on arm64 and linked in, turns
// DXBC into libraries for the device inside the guest (wm_shader.c, which
// also keeps the first slice's stand-in for the triangle, on request). The
// task controls go to ruxnwddm, the WDDM driver, by escapes (pvg_kmt.c).
//
// Every function logs its name the first time it is called, to
// winemetal-pvg.log beside the DLL, so a run shows what DXMT really calls.


#include "wm_internal.h"

CRITICAL_SECTION lock;
CONDITION_VARIABLE retire_cv = CONDITION_VARIABLE_INIT;
ULONG64 max_objects, max_resources, max_buffers, wm_task_bytes;	// the driver's limits
bool wm_own_ring;
static uint32_t next_number = 1;

// ---------------------------------------------------------------------
// The log.

static HANDLE log_file = INVALID_HANDLE_VALUE;
static bool to_stderr = true;	// the test programs' own console
// Inside the user-mode driver with no log file (a sandboxed process, such as
// Edge's GPU process, may not write C:\ruxnlog): each line goes to the
// kernel driver, which keeps it while Parameters\SandboxLog is 1 (klog.c).
static bool to_kernel;

// Failures said on this thread since the user-mode driver last asked
// (RuxnTakeFailures): a create in DXMT that winemetal could not make (out
// of object numbers or memory, a refused placement) must fail to the
// program, not hand it a resource with nothing behind it (run rn80: past
// 1,024 objects the program got a target that drew nowhere).
static _Thread_local unsigned failures;

__declspec(dllexport) unsigned WINAPI RuxnTakeFailures(void)
{
	unsigned n = failures;

	failures = 0;
	return n;
}

// Work lost for a reason of winemetal's own (no handle, no number, no
// memory, a command buffer it could not build): a FAILED line of those
// kinds (lost_work_lines) said while no create is under way
// (RuxnCreating), so no program call can return it. The user-mode driver asks RuxnWorkLost at each present, flush and
// map and then reports the device removed, so the program stops or makes
// its device again instead of showing pictures that were never drawn (run
// rn83: the handle table full, frames drew nothing, a wrong colour read
// back). A submit the device refused (STATUS_DEVICE_DATA_ERROR) is not
// counted here: it has its own handling.
static _Thread_local bool creating;
static volatile LONG work_lost;

// The FAILED lines that mean work is lost: a table ran out, or a command
// buffer could not be built or sent. Not an answer such as a view format
// the device does not take (run rn87: Edge's view of format 860420, made
// by DXMT at a draw, was counted, and the device it reported removed left
// Edge's WebGL white).
static const char *const lost_work_lines[] = {
	"out of object", "no buffer object", "control bo_create", "control object_create",
	"commandBuffer", "encoder", "command buffer", "segments", "too many events", "too big",
	"commit with",
};

static bool means_lost_work(const char *line)
{
	unsigned i;

	for (i = 0; i < sizeof(lost_work_lines) / sizeof(lost_work_lines[0]); i++) {
		if (strstr(line, lost_work_lines[i]))
			return true;
	}
	return false;
}

__declspec(dllexport) void WINAPI RuxnCreating(BOOL on)
{
	creating = on != FALSE;
}

__declspec(dllexport) unsigned WINAPI RuxnWorkLost(void)
{
	return (unsigned)work_lost;
}

void pvg_log(const char *format, ...)
{
	char line[512];
	va_list args;
	DWORD written;
	int n;

	bool lost = false;

	va_start(args, format);
	n = vsnprintf(line, sizeof(line) - 2, format, args);
	va_end(args);
	if (n < 0)
		return;
	if (!strncmp(format, "FAILED", 6)) {
		failures++;
		lost = !creating && means_lost_work(line) && !strstr(line, "status 0xc000009c") &&
		       InterlockedIncrement(&work_lost) == 1;
	}
	if (n > (int)sizeof(line) - 3)
		n = sizeof(line) - 3;
	// A failure goes to the user-mode driver's log too, which runs collect
	// (inside a game this log goes to the kernel): the first 256, then
	// every 256th.
	if (!strncmp(format, "FAILED", 6) && wm_tracing()) {
		line[n] = 0;
		wm_trace_say("failed", line);
	} else if (!strncmp(format, "FAILED", 6)) {
		static volatile LONG said;
		LONG count = InterlockedIncrement(&said);

		if (count <= 256 || !(count % 256)) {
			line[n] = 0;
			wm_umd_line(line);
		}
	}
	line[n++] = '\r';
	line[n++] = '\n';
	if (log_file != INVALID_HANDLE_VALUE)
		WriteFile(log_file, line, (DWORD)n, &written, NULL);
	if (to_stderr)
		WriteFile(GetStdHandle(STD_ERROR_HANDLE), line, (DWORD)n, &written, NULL);
	if (to_kernel && log_file == INVALID_HANDLE_VALUE && !pvg_kmt_log(line, (unsigned)n - 2))
		to_kernel = false;
	if (lost)
		pvg_log("work lost: the first in this process (the line above); the device is reported removed");
}

bool wm_log_in_kernel(void)
{
	return log_file == INVALID_HANDLE_VALUE && to_kernel;
}

bool wm_lab_log_on(void)
{
	return log_file != INVALID_HANDLE_VALUE || to_kernel;
}

// Beside the DLL, or, when it is loaded from the driver store (inside
// ruxnwddm's user-mode driver, where nothing can be written beside it), in
// the lab's folder C:\ruxnlog as wm-PID.log, if that folder exists.
static void open_log(HINSTANCE self)
{
	WCHAR path[MAX_PATH];
	DWORD n = GetModuleFileNameW(self, path, MAX_PATH - 20);
	WCHAR *slash;

	if (!n || n >= MAX_PATH - 20)
		return;
	// Inside the user-mode driver the program's console is not ours to
	// write to (run rn16: spin's window filled with our lines).
	if (wcsstr(path, L"DriverStore")) {
		to_stderr = false;
		to_kernel = true;
#ifdef RUXN_LAB_LOG
		if (GetFileAttributesW(L"C:\\ruxnlog") == INVALID_FILE_ATTRIBUTES)
			return;
		swprintf(path, MAX_PATH, L"C:\\ruxnlog\\wm-%lu.log", GetCurrentProcessId());
		// Written through, so that a guest ended at once after a GPU
		// fault still has the lines on its disk (run rn79 lost them).
		// Added to, not begun again: a process that makes its device
		// again loads winemetal again, and the lines of its first
		// device were lost (rn119, Wine's tests).
		log_file = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ, NULL, OPEN_ALWAYS,
				       FILE_ATTRIBUTE_NORMAL | FILE_FLAG_WRITE_THROUGH, NULL);
#endif
		return;
	}
	slash = wcsrchr(path, L'\\');
	if (!slash)
		return;
	wcscpy(slash + 1, L"winemetal-pvg.log");
	log_file = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
			       FILE_ATTRIBUTE_NORMAL, NULL);
}

// A line for the user-mode driver's log (RUXNUMD_LOG) as well: inside a
// game winemetal's own log goes to the kernel, which no run collects.
void wm_umd_line(const char *line)
{
	static void(WINAPI *umd_line)(const char *);
	static bool looked;

	if (!looked) {
		HMODULE umd = GetModuleHandleW(L"ruxnumd.dll");

		if (!umd)
			umd = GetModuleHandleW(L"ruxnumd32.dll");
		if (umd)
			umd_line = (void(WINAPI *)(const char *))(void *)GetProcAddress(umd, "RuxnUmdLogLine");
		// The 32-bit driver exports it with its stdcall decoration.
		if (umd && !umd_line)
			umd_line = (void(WINAPI *)(const char *))(void *)GetProcAddress(umd, "_RuxnUmdLogLine@4");
		looked = true;
	}
	if (umd_line)
		umd_line(line);
}

// Notes (dropped state and the like) and refusals (a command buffer not
// submitted, and why): each distinct one logged the first time, here and
// in the user-mode driver's log, and counted; the counts go with the
// "alive" line.
#define MOST_NOTED 64
static const char *noted[MOST_NOTED];
static unsigned noted_times[MOST_NOTED];
static unsigned noted_count;
static char refused[MOST_NOTED][160];
static unsigned refused_times[MOST_NOTED];
static unsigned refused_count;

void note_once(const char *what)
{
	char line[200];
	unsigned i;

	wm_trace_say("dropped or changed", what);
	for (i = 0; i < noted_count; i++)
		if (noted[i] == what || !strcmp(noted[i], what)) {
			noted_times[i]++;
			return;
		}
	if (noted_count < MOST_NOTED) {
		// A copy: a note may be made in a caller's buffer.
		char *copy = _strdup(what);

		noted_times[noted_count] = 1;
		noted[noted_count++] = copy ? copy : "(no memory for the note)";
	}
	pvg_log("dropped: %s", what);
	snprintf(line, sizeof(line), "dropped (first time): %s", what);
	wm_umd_line(line);
}

// The first use of a feature that is carried (a kind of texture, a view):
// a line once, here and in the user-mode driver's log, not counted as
// anything dropped.
void note_first(const char *what)
{
	static const char *seen[MOST_NOTED];
	static unsigned seen_count;
	char line[200];
	unsigned i;

	for (i = 0; i < seen_count; i++)
		if (seen[i] == what || !strcmp(seen[i], what))
			return;
	if (seen_count < MOST_NOTED)
		seen[seen_count++] = what;
	pvg_log("first: %s", what);
	snprintf(line, sizeof(line), "first (carried): %s", what);
	wm_umd_line(line);
}

void wm_note_refused(const char *kind, const char *why)
{
	char line[220];
	unsigned i;

	snprintf(line, sizeof(line), "%s encoder refused, its command buffer not submitted", kind);
	wm_trace_say(line, why);
	for (i = 0; i < refused_count; i++)
		if (!strcmp(refused[i], why)) {
			refused_times[i]++;
			return;
		}
	if (refused_count < MOST_NOTED) {
		snprintf(refused[refused_count], sizeof(refused[0]), "%s", why);
		refused_times[refused_count++] = 1;
	}
	snprintf(line, sizeof(line), "command buffer not submitted (first time), %s encoder: %s", kind, why);
	wm_umd_line(line);
}

static void say_noted(void)
{
	char line[200];
	unsigned i;

	for (i = 0; i < refused_count; i++) {
		snprintf(line, sizeof(line), "refused %u times: %s", refused_times[i], refused[i]);
		pvg_log("%s", line);
		wm_umd_line(line);
	}
	for (i = 0; i < noted_count; i++) {
		snprintf(line, sizeof(line), "dropped %u times: %s", noted_times[i], noted[i]);
		pvg_log("%s", line);
		wm_umd_line(line);
	}
}


// Whether the process is ending: ntdll says so from the moment ExitProcess
// starts letting DLLs go, before DXMT's own (loaded after this one, so let
// go of first) releases what it holds.
bool wm_process_ending(void)
{
	static BOOLEAN(NTAPI *shutting)(void);

	if (!shutting)
		shutting = (BOOLEAN(NTAPI *)(void))(void *)GetProcAddress(GetModuleHandleW(L"ntdll.dll"),
									  "RtlDllShutdownInProgress");
	return shutting && shutting();
}

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved)
{
	(void)reserved;
	if (reason == DLL_PROCESS_ATTACH) {
		DisableThreadLibraryCalls(instance);
		InitializeCriticalSection(&lock);
		open_log(instance);
		pvg_log("winemetal over ruxnpvg: loaded");
	} else if (reason == DLL_PROCESS_DETACH) {
		wm_residency_say();
		wm_memory_report();
		pvg_log("winemetal over ruxnpvg: unloaded");
	}
	return TRUE;
}

// ---------------------------------------------------------------------
// The device and its memory.

// The kernel's answer for a handle whose task went with a power-down
// (STATUS_DEVICE_NOT_READY): the device this process drew on is gone, and
// nothing it draws reaches the screen again (run rn23b: after a resume from
// fast startup). Said once, plainly, in the log.
#define TASK_GONE ((LONG)0xC00000A3L)
#define GRAPHICS_KERNEL_REFUSED ((LONG)0xC0000001L)	// STATUS_UNSUCCESSFUL from D3DKMTEscape
static volatile LONG device_lost, kernel_gone;

BOOL wm_control(const char *what, DWORD code, const void *in, DWORD in_size, void *out, DWORD out_size)
{
	LONG status;

	if (kernel_gone)
		return FALSE;
	if (!pvg_kmt_control(code, in, in_size, out, out_size, &status)) {
		// At exit nothing more reaches the driver, and nothing needs to.
		if (wm_process_ending())
			return FALSE;
		// An escape the graphics kernel itself turned away (the driver
		// sets its own status in the escape): the process's kernel
		// objects are being taken down, as when a program is ended from
		// outside (runs rn55, rn56: every later control failed the same
		// way, hundreds of lines). Said once; nothing more is sent.
		if (status == GRAPHICS_KERNEL_REFUSED) {
			kernel_gone = 1;
			pvg_log("the graphics kernel takes no more escapes from this process (%s): it is being ended",
				what);
			return FALSE;
		}
		if (status == TASK_GONE && !InterlockedExchange(&device_lost, 1))
			pvg_log("the task is gone (a power-down): the device is lost");
		pvg_log("FAILED: control %s: status 0x%08lx", what, (unsigned long)status);
		wm_last_status = status;
		return FALSE;
	}
	return TRUE;
}

static ULONG64 param(ULONG which)
{
	struct ruxnpvg_get_param p;

	memset(&p, 0, sizeof(p));
	p.param = which;
	if (!wm_control("get_param", RUXNPVG_IOCTL_GET_PARAM, &p, sizeof(p), &p, sizeof(p)))
		return 0;
	return p.value;
}

static void log_line(const char *line)
{
	pvg_log("%s", line);
}

// The task is this process's, through a kernel device on ruxnwddm's
// adapter (pvg_kmt.c).
bool wm_open_device(void)
{
	static bool opened;
	char async_env[16];
	bool allow_async = true;

	if (opened)
		return !pvg_kmt_kosm_only() || wm_kosm_on;
	if (!pvg_kmt_open(log_line))
		return false;
	opened = true;
	wm_kosm_try_open();
	// This adapter only has Kosmodrom. Its shell and DWM use the same path
	// as other processes, and no PVG placement scratch or limits are needed.
	if (pvg_kmt_kosm_only())
		return wm_kosm_on;
	if (GetEnvironmentVariableA("RUXN_ASYNC_SUBMIT", async_env, sizeof(async_env)) &&
	    !strcmp(async_env, "0"))
		allow_async = false;
	max_objects = param(RUXNPVG_PARAM_MAX_OBJECTS);
	max_resources = param(RUXNPVG_PARAM_MAX_RESOURCES);
	max_buffers = param(RUXNPVG_PARAM_MAX_BUFFERS);
	wm_task_bytes = param(RUXNPVG_PARAM_TASK_BYTES);
	wm_own_ring = allow_async && param(RUXNPVG_PARAM_OWN_RING) != 0;
	pvg_log("ruxnwddm: interface version %llu, protocol %llu, own_ring %d, task %llu MiB",
		param(RUXNPVG_PARAM_UAPI_VERSION), param(RUXNPVG_PARAM_PROTOCOL_VERSION),
		(int)wm_own_ring, wm_task_bytes >> 20);
	pvg_log("ruxnwddm: at most %llu objects, %llu resources and %llu command buffers a submit", max_objects,
		max_resources, max_buffers);
	wm_place_prepare();
	return true;
}


// An object in the task, as pvgtri makes them: the driver writes the
// description's head from the buffer object, offset and size, and the
// tail follows.
bool create_object(uint32_t number, ULONG kind, const struct memory *m, ULONG flags, const void *tail,
			  ULONG tail_size)
{
	UCHAR in[sizeof(struct ruxnpvg_object_create) + PVG_WIRE_MOST_DESCRIPTION];
	struct ruxnpvg_object_create *create = (void *)in;

	if (tail_size > PVG_WIRE_MOST_DESCRIPTION)
		return false;
	memset(create, 0, sizeof(*create));
	create->id = number;
	create->kind = kind;
	create->flags = flags;
	if (m) {
		create->handle = m->chunk->handle;
		create->offset = m->offset;
		create->size = m->length;
	}
	create->data_size = tail_size;
	if (tail_size)
		memcpy(in + sizeof(*create), tail, tail_size);
	if (!wm_control("object_create", RUXNPVG_IOCTL_OBJECT_CREATE, in, sizeof(*create) + tail_size, NULL, 0)) {
		pvg_log("FAILED: that was object %u of kind %lu", number, kind);
		return false;
	}
	wm_census_made(number, kind, tail, tail_size);
	return true;
}

// An object that names no memory: a texture over a surface (kind 11), whose
// handle is the surface's as the driver's OBJECT_CREATE takes it, or a view
// of one (kind 8), with no handle.
bool wm_create_bare_object(uint32_t number, ULONG kind, ULONG handle, const void *tail, ULONG tail_size)
{
	UCHAR in[sizeof(struct ruxnpvg_object_create) + PVG_WIRE_MOST_DESCRIPTION];
	struct ruxnpvg_object_create *create = (void *)in;

	if (tail_size > PVG_WIRE_MOST_DESCRIPTION)
		return false;
	memset(create, 0, sizeof(*create));
	create->id = number;
	create->kind = kind;
	create->handle = handle;
	create->data_size = tail_size;
	memcpy(in + sizeof(*create), tail, tail_size);
	if (!wm_control("object_create", RUXNPVG_IOCTL_OBJECT_CREATE, in, sizeof(*create) + tail_size, NULL, 0)) {
		pvg_log("FAILED: that was object %u of kind %lu over nothing of its own", number, kind);
		return false;
	}
	wm_census_made(number, kind, tail, tail_size);
	return true;
}

// Every 2,000 submits, how much of the process is alive: its task's object
// numbers in use, winemetal's handles, the handles that went, its memory
// (runs rn75, rn76: Edge's GPU process gave nothing back and faulted the
// GPU with 1,014 of 1,024 numbers taken). It shows whether a process's
// objects stay flat.
void wm_say_live_now_and_then(void)
{
	static unsigned submits;

	if (++submits % 2000)
		return;
	pvg_log("alive after %u submits: %u task object numbers, %u handles in use, %llu handles gone, "
		"%llu bytes of chunks", submits, next_number - 1 - free_number_count,
		object_count - 1 - wm_free_handle_count(), (unsigned long long)objects_destroyed,
		(unsigned long long)wm_allocated_bytes());
	wm_memory_say_live();
	wm_residency_say();
	wm_passprof_say();
	say_noted();
}

// Object numbers given back by destroyed objects, used again first.
uint32_t free_numbers[TASK_NUMBERS_KEPT];
unsigned free_number_count;

uint32_t wm_numbers_taken(void)
{
	return next_number - 1;
}

uint32_t wm_take_number(void)
{
	uint32_t number;
	bool retried = false;

retry:
	if (free_number_count) {
		number = free_numbers[--free_number_count];
		wm_broken_clear(number);
		return number;
	}
	if (max_objects && next_number >= max_objects) {
		if (!retried && !wm_on_retire_thread() &&
		    (wm_in_flight_active() || wm_has_deferred_destroys())) {
			wm_drain_in_flight();
			retried = true;
			goto retry;
		}
		{
			char census[400];

			wm_census(census, sizeof(census));
			pvg_log("FAILED: out of object numbers (%llu): %s", max_objects, census);
		}
		return 0;
	}
	// How near the task's table is to full, said when it passes these
	// marks (runs rn75, rn76: Edge's GPU process faulted the GPU with its
	// numbers at about 1,014 of 1,024 and none given back).
	if (max_objects && (next_number == max_objects / 2 || next_number == max_objects - max_objects / 8 ||
			    next_number == max_objects - 24 || next_number == max_objects - 4))
		pvg_log("object numbers: %u taken, %u given back and free", next_number, free_number_count);
	return next_number++;
}

// ---------------------------------------------------------------------
// The device.

static obj_handle_t the_device, the_array;

obj_handle_t WMTCopyAllDevices(void)
{
	CALLED();
	EnterCriticalSection(&lock);
	if (!the_array && wm_open_device()) {
		the_device = new_object(K_DEVICE);
		the_array = new_object(K_ARRAY);
		objects[the_array].u.array.first = the_device;
		objects[the_array].u.array.count = 1;
	}
	LeaveCriticalSection(&lock);
	return the_array;
}

uint64_t MTLDevice_recommendedMaxWorkingSetSize(obj_handle_t dev)
{
	CALLED();
	(void)dev;
	if (wm_kosm_on)
		return wm_kosm_working_set();
	return wm_task_bytes ? wm_task_bytes : (4ull << 30);
}

uint64_t MTLDevice_currentAllocatedSize(obj_handle_t dev)
{
	CALLED();
	(void)dev;
	if (wm_kosm_on)
		return wm_kosm_allocated_bytes();
	return wm_allocated_bytes();
}

obj_handle_t MTLDevice_name(obj_handle_t dev)
{
	obj_handle_t h;

	CALLED();
	(void)dev;
	EnterCriticalSection(&lock);
	h = new_string("ruxnpvg paravirtual GPU");
	LeaveCriticalSection(&lock);
	return h;
}

uint64_t MTLDevice_registryID(obj_handle_t dev)
{
	LUID luid = pvg_kmt_adapter_luid();
	uint64_t bits = ((uint64_t)(uint32_t)luid.HighPart << 32) | luid.LowPart;

	CALLED();
	// DXMT decodes a Metal registry ID in big-endian order for both
	// GetDesc and D3DKMTOpenAdapterFromLuid.
	return dev && dev == the_device ? __builtin_bswap64(bits) : 0;
}

bool MTLDevice_hasUnifiedMemory(obj_handle_t dev)
{
	CALLED();
	(void)dev;
	return true;
}

// The host is an M4: GPU family 9, Metal 3.
bool MTLDevice_supportsFamily(obj_handle_t dev, enum WMTGPUFamily family)
{
	CALLED();
	(void)dev;
	return (family >= WMTGPUFamilyApple1 && family <= WMTGPUFamilyApple9) || family == WMTGPUFamilyMac2 ||
	       (family >= WMTGPUFamilyCommon1 && family <= WMTGPUFamilyCommon3) || family == WMTGPUFamilyMetal3;
}

// Every BC format was drawn through the helper as Metal on the Mac draws the
// same bytes (harness/kinds.sh); levels smaller than a block are left out.
bool MTLDevice_supportsBCTextureCompression(obj_handle_t dev)
{
	CALLED();
	(void)dev;
	return true;
}

bool MTLDevice_supportsTextureSampleCount(obj_handle_t dev, uint8_t count)
{
	CALLED();
	(void)dev;
	return count == 1 || count == 2 || count == 4;
}

uint64_t MTLDevice_minimumLinearTextureAlignmentForPixelFormat(obj_handle_t dev, enum WMTPixelFormat format)
{
	CALLED();
	(void)dev;
	(void)format;
	return 16;
}

void MTLDevice_setShouldMaximizeConcurrentCompilation(obj_handle_t dev, bool value)
{
	CALLED();
	(void)dev;
	(void)value;
}

// The host's macOS, 27.2.1.
void WMTGetOSVersion(uint64_t *major, uint64_t *minor, uint64_t *patch)
{
	CALLED();
	if (major)
		*major = 27;
	if (minor)
		*minor = 2;
	if (patch)
		*patch = 1;
}

bool WMTSetMetalShaderCachePath(const char *path)
{
	CALLED();
	return path != NULL && path[0] != '\0';
}
