// SPDX-License-Identifier: MIT
// Run by tests/lock-wait.sh. Winemetal has one lock. A thread that waits for
// the Mac, which can take as long as a pipeline build, must not keep it: the
// others read fences, make resources, free them and commit. And a create must
// not fail because the Mac is busy.
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "wm_kosm_enc_priv.h"
#include "wm_kosm_rt.h"
#include "mac.h"

#define BUILD_MS	120000u	// as seen in a game
#define AT_ONCE_MS	4000u	// of the test's time: 0.1 s here

bool RuxnKosmGpuLost(void);

static obj_handle_t queue, event;
static unsigned half;	// of a long scene
static _Atomic unsigned bad;

static void check(bool ok, const char *what)
{
	if (!ok && atomic_fetch_add(&bad, 1) < 8)
		printf("     wrong: %s\n", what);
}

static const void *last_placeholder;
static unsigned placeholders, omitted_patches;

void lens_fault(unsigned kind, const void *place, const char *detail)
{
	if (!TryAcquireSRWLockExclusive(&obj_lock)) {
		check(false, "Lens called while holding the object table");
		return;
	}
	ReleaseSRWLockExclusive(&obj_lock);
	if (kind == LENS_LEFT_OUT) {
		check(strstr(detail, "draw of patches") != NULL, "only the draw lost work");
		omitted_patches++;
		return;
	}
	check(kind == LENS_STAND_IN && place != last_placeholder, "the placeholder's own site");
	check(!strcmp(detail, placeholders ? "compute" : "render"), "the placeholder's name");
	last_placeholder = place;
	placeholders++;
}

static void patch_draws(void)
{
	obj_handle_t pool = NSAutoreleasePool_alloc_init();
	obj_handle_t cb = MTLCommandQueue_commandBuffer(queue);
	struct WMTRenderPassInfo pass = {0};
	obj_handle_t enc = MTLCommandBuffer_renderCommandEncoder(cb, &pass);
	struct wmtcmd_base factors = {.type = WMTRenderCommandSetTessellationFactorBuffer};
	struct wmtcmd_base draw = {.type = WMTRenderCommandDrawPatches};

	__atomic_store_n(&lens_keywords, LENS_LIGHT, __ATOMIC_RELAXED);
	MTLRenderCommandEncoder_encodeCommands(enc, &factors);
	MTLRenderCommandEncoder_encodeCommands(enc, &draw);
	draw.type = WMTRenderCommandDrawPatchesIndirect;
	MTLRenderCommandEncoder_encodeCommands(enc, &draw);
	__atomic_store_n(&lens_keywords, 0, __ATOMIC_RELAXED);
	check(omitted_patches == 2, "one omission for each tessellation draw");
	MTLCommandEncoder_endEncoding(enc);
	NSObject_release(pool);
}

static void placeholders_bound(void)
{
	obj_handle_t a = new_object(K_PLACEHOLDER), b = new_object(K_PLACEHOLDER);

	strcpy(objects[a].u.placeholder_name, "render");
	strcpy(objects[b].u.placeholder_name, "compute");
	__atomic_store_n(&lens_keywords, LENS_LIGHT, __ATOMIC_RELAXED);
	wm_kosm_lookup_render_pso(a, NULL, NULL, NULL);
	wm_kosm_lookup_compute_pso(b, NULL, NULL);
	__atomic_store_n(&lens_keywords, 0, __ATOMIC_RELAXED);
	check(placeholders == 2, "one event for each binding");
	NSObject_release(a);
	NSObject_release(b);
}

static uint64_t since;
static void begin(void) { since = GetTickCount64(); }
static void within(uint64_t most, const char *what)
{
	uint64_t ms = GetTickCount64() - since;

	if (ms > most) {
		printf("     %s: %llu s\n", what, (unsigned long long)ms / 1000);
		check(false, "a thread with other work had to wait");
	}
	begin();
}
static void at_once(const char *what) { within(AT_ONCE_MS, what); }

static obj_handle_t new_buffer(uint64_t length, bool private)
{
	struct WMTBufferInfo info = { .length = length };

	if (private)
		info.options = WMTResourceStorageModePrivate;
	return MTLDevice_newBuffer(0, &info);
}

static struct WMTTextureInfo texture_info(uint32_t side)
{
	return (struct WMTTextureInfo){
		.pixel_format = WMTPixelFormatRGBA8Unorm, .width = side, .height = side, .depth = 1, .array_length = 1,
		.type = WMTTextureType2D, .mipmap_level_count = 1, .sample_count = 1, .usage = WMTTextureUsageShaderRead,
		.options = WMTResourceStorageModePrivate,
	};
}

static obj_handle_t new_texture(uint32_t side)
{
	struct WMTTextureInfo info = texture_info(side);

	return MTLDevice_newTexture(0, &info);
}

static bool new_pipeline(uint32_t bytes, unsigned seed)
{
	uint8_t *code = malloc(bytes);
	obj_handle_t err = 0;

	for (uint32_t i = 0; i < bytes; i++)
		code[i] = (uint8_t)(i * 7 + seed + (i >> 8));
	obj_handle_t data = DispatchData_alloc_init((uintptr_t)code, bytes);
	obj_handle_t library = MTLDevice_newLibrary(0, data, &err);
	obj_handle_t function = library ? MTLLibrary_newFunction(library, "cs_main") : 0;
	struct WMTComputePipelineInfo info = { .compute_function = function };
	obj_handle_t pipeline = function ? MTLDevice_newComputePipelineState(0, &info, &err) : 0;

	NSObject_release(function);
	NSObject_release(library);
	NSObject_release(data);
	NSObject_release(pipeline);
	free(code);
	return pipeline;
}

static obj_handle_t commit(uint64_t signal)
{
	obj_handle_t pool = NSAutoreleasePool_alloc_init();
	obj_handle_t cb = MTLCommandQueue_commandBuffer(queue);
	obj_handle_t enc = MTLCommandBuffer_computeCommandEncoder(cb, false);

	NSObject_retain(cb);
	MTLCommandEncoder_endEncoding(enc);
	if (signal)
		MTLCommandBuffer_encodeSignalEvent(cb, event, signal);
	MTLCommandBuffer_commit(cb);
	NSObject_release(pool);
	return cb;
}

static unsigned bound_event, encoded_event;
static _Atomic int cpu_event;

void lens_sync(HANDLE handle, ULONG id, ULONG64 value)
{
	check(id && value == 12, "exact queue signal");
	if (handle) {
		check(handle == &cpu_event, "the event given to Flush1");
		bound_event = id;
	} else {
		encoded_event = id;
	}
}

void lens_writer(ULONG64 token, ULONG ctx, ULONG serial, ULONG64 commit_no)
{
	check(false, "unexpected surface");
}

static void flush_events(void)
{
	__atomic_store_n(&lens_keywords, LENS_DEEP, __ATOMIC_RELAXED);
	MTLSharedEvent_setWin32EventAtValue(event, 0, (void *)&cpu_event, 12);
	NSObject_release(commit(12));
	__atomic_store_n(&lens_keywords, 0, __ATOMIC_RELAXED);
	check(bound_event && bound_event == encoded_event, "Flush1 and the encoder name the same event");
}

static pthread_t start(void *(*run)(void *), void *arg)
{
	pthread_t t;

	pthread_create(&t, NULL, run, arg);
	return t;
}

// Shaders until the staging ring is full behind the build.
static _Atomic bool loader_done;
static void *load_shaders(void *unused)
{
	for (unsigned i = 0; i < 60; i++)
		check(new_pipeline(200000, i), "no pipeline");
	loader_done = true;
	return unused;
}

static void *read_texture(void *unused)
{
	static uint8_t pixels[64 * 64 * 4];
	obj_handle_t t = new_texture(64);

	MTLTexture_getBytes(t, (struct WMTOrigin){0}, (struct WMTSize){ 64, 64, 1 }, 0, 0,
			    (struct WMTMemoryPointer){ pixels }, 256, 0);
	NSObject_release(t);
	loader_done = true;
	return unused;
}

// Work for the GPU behind a pipeline that takes long.
static void begin_build(void)
{
	mac_build_ms = BUILD_MS;
	check(new_pipeline(1000, 1), "no pipeline");
	NSObject_release(commit(1));
	while (!mac_pipelines)
		Sleep(10);
	mac_build_ms = 0;
}

// What the other threads of a program do meanwhile.
static void others_work(void)
{
	static _Atomic int woke;

	begin();
	for (unsigned i = 0; i < 40; i++) {
		check(!MTLSharedEvent_signaledValue(event), "a fence raised before its work");
		at_once("reading a fence");
		MTLSharedEvent_setWin32EventAtValue(event, 0, (void *)&woke, 1);
		at_once("an event for a fence");
		obj_handle_t b = new_buffer(100000, i & 1), t = new_texture(32);

		check(b && t, "no buffer or texture");
		at_once("making a buffer and a texture");
		NSObject_release(commit(0));
		at_once("a commit");
		NSObject_release(b);
		NSObject_release(t);
		at_once("freeing them");
		if (bad)
			break;
		Sleep(200);
	}
}

static void shaders_behind_a_build(void)
{
	begin_build();
	pthread_t t = start(load_shaders, NULL);

	Sleep(4000);
	check(!loader_done, "the staging ring did not fill");
	others_work();
	pthread_join(t, NULL);
}

static void readback_behind_a_build(void)
{
	begin_build();
	pthread_t t = start(read_texture, NULL);

	Sleep(4000);
	check(!loader_done, "the texture was read before its work was done");
	others_work();
	pthread_join(t, NULL);
}

// A level goes while nothing completes: far more to free than fits a table.
static void much_freed_behind_a_build(void)
{
	enum { MANY = 12000 };
	static obj_handle_t textures[MANY];

	for (unsigned i = 0; i < MANY; i++)
		check(textures[i] = new_texture(16), "no texture");
	begin_build();
	begin();
	for (unsigned i = 0; i < MANY; i++)
		NSObject_release(textures[i]);
	within(40000, "freeing 12000 textures");	// 1 s here, for the sanitizers
	mac_check_quiet();
	unsigned gone = mac_destroyed;

	for (unsigned i = 0; i < 4; i++) {	// each clears up behind the last
		NSObject_release(commit(0));
		mac_check_quiet();
	}
	check(gone < MANY && mac_destroyed >= MANY, "textures forgotten");
}

// Libraries larger than the staging ring, behind a build and after it. Their
// memory goes back, but not before the Mac has read them.
static void large_libraries(void)
{
	begin_build();
	for (unsigned i = 0; i < 6; i++)
		check(new_pipeline((3u << 20) + i * 4000000, i), "no large pipeline");
	check(new_pipeline(1u << 20, 7) && new_pipeline((1u << 20) + 1, 8), "no pipeline at the limit");
	mac_check_quiet();
	NSObject_release(commit(0));
	mac_check_quiet();
	check(new_pipeline(20u << 20, 9), "no large pipeline after the build");
	mac_check_quiet();
	NSObject_release(commit(0));
	check(mac_large_regions() == 0, "a library's memory stays");
	unsigned before = log_failed;
	void *huge = calloc(1, 257u << 20);
	obj_handle_t err = 0, data = DispatchData_alloc_init((uintptr_t)huge, 257u << 20);
	char why[200] = "";

	check(!MTLDevice_newLibrary(0, data, &err) && err, "more than the Mac takes");
	NSString_getCString(NSObject_description(err), why, sizeof(why), WMTUTF8StringEncoding);
	check(strstr(why, "269484032 bytes are more"), "the error does not say why");
	check(log_failed == before + 1, "the log does not say why");
	log_failed = before;
	NSObject_release(data);
	free(huge);
}

// The Mac reads nothing for a while: creates take that long, and succeed.
static void *create_some(void *arg)
{
	obj_handle_t h = arg ? new_texture(64) : new_buffer(3u << 20, false);

	check(h, "a create failed, as the Mac was busy");
	NSObject_release(h);
	return NULL;
}

static void creates_wait_for_a_busy_mac(void)
{
	NSObject_release(commit(0));	// has the memory for the next ones
	mac_check_quiet();
	mac_blocked = GetTickCount64() + 60000;
	pthread_t t[2] = { start(create_some, (void *)1), start(create_some, NULL) };

	Sleep(2000);
	begin();
	for (unsigned i = 0; i < 8 && !bad; i++) {
		MTLSharedEvent_signaledValue(event);
		at_once("reading a fence");
		NSObject_release(commit(0));
		at_once("a commit");
		Sleep(500);
	}
	pthread_join(t[0], NULL);
	pthread_join(t[1], NULL);
}

// The ring is full, and threads that would commit wait for room in it.
static _Atomic bool flooded;
static void *flood(void *unused)
{
	for (unsigned i = 1; i <= 20000; i++)	// 16 bytes each, more than the ring
		MTLSharedEvent_signalValue(event, i);
	flooded = true;
	return unused;
}

static void *some_commits(void *unused)
{
	for (unsigned i = 0; i < 2; i++)
		NSObject_release(commit(20000 + i));
	return unused;
}

static void full_ring(void)
{
	pthread_t t[8];

	NSObject_release(commit(0));	// has the memory for the next ones
	mac_check_quiet();
	mac_blocked = GetTickCount64() + 60000;
	t[0] = start(flood, NULL);
	Sleep(20000);
	check(!flooded, "the ring did not fill");
	for (int i = 1; i < 8; i++)
		t[i] = start(some_commits, NULL);
	Sleep(4000);
	begin();
	for (unsigned i = 0; i < 20 && !bad; i++) {
		MTLSharedEvent_signaledValue(event);
		at_once("reading a fence");
		NSObject_release(NSString_string("x", 0));
		at_once("an object of no concern to the Mac");
		Sleep(200);
	}
	for (int i = 0; i < 8; i++)
		pthread_join(t[i], NULL);
	mac_check_quiet();
	check(mac_commits == 15, "commits lost");
}

static void *create_for_ever(void *unused)
{
	check(!new_texture(64), "a texture of a Mac that hangs");
	return unused;
}

static void *shaders_for_ever(void *unused)
{
	for (unsigned i = 0; i < 60; i++)
		new_pipeline(200000, i);
	return unused;
}

static void mac_that_hangs(void)
{
	stand_in_scale = 200;
	mac_hangs = true;
	Sleep(500);
	uint64_t start_ms = GetTickCount64();
	pthread_t t[3] = { start(shaders_for_ever, NULL), start(create_for_ever, NULL), start(read_texture, NULL) };

	for (int i = 0; i < 3; i++)
		pthread_join(t[i], NULL);
	uint64_t ms = GetTickCount64() - start_ms;

	check(RuxnKosmGpuLost(), "not lost");
	check(ms >= 600000, "given up early");
	printf("     given up after %llu s\n", (unsigned long long)ms / 1000);
}

// A texture over a buffer's bytes is the last to hold the buffer.
static obj_handle_t texture_over_bytes(uint64_t length)
{
	struct WMTTextureInfo info = texture_info(64);
	obj_handle_t b = new_buffer(length, false), t;

	info.type = WMTTextureTypeTextureBuffer;
	info.height = 1;
	t = MTLBuffer_newTexture(b, &info, 0, 256);
	check(b && t, "no texture over a buffer");
	NSObject_release(b);
	return t;
}

// Much goes when a commit is done, and much is made, while the Mac builds a
// pipeline but reads on: nobody sleeps for room in the ring.
static void much_goes_and_comes(void)
{
	enum { MANY = 30000 };
	static obj_handle_t fences[MANY];

	NSObject_release(commit(0));
	for (unsigned i = 0; i < MANY; i++)
		fences[i] = MTLDevice_newFence(0);
	mac_check_quiet();
	begin_build();
	for (unsigned i = 0; i < MANY; i++)
		NSObject_release(fences[i]);
	mac_check_quiet();
	unsigned built = mac_pipelines, slept = mac_ring_waits;

	mac_build_ms = BUILD_MS;
	new_pipeline(1000, 2);
	EnterCriticalSection(&lock);
	wm_kosm_publish();
	LeaveCriticalSection(&lock);
	while (mac_pipelines == built)
		Sleep(10);
	mac_blocked = GetTickCount64() + 4000;	// not even if it reads nothing for a moment
	NSObject_release(commit(0));	// tells of what went
	for (unsigned i = 0; i < 40; i++) {
		NSObject_release(MTLDevice_newFence(0));
		NSObject_release(commit(0));
	}
	printf("     slept %u times after a clearing up", mac_ring_waits - slept);
	check(mac_ring_waits == slept, "slept for room after a clearing up");
	slept = mac_ring_waits;
	stand_in_patience = 500;	// the stand-in may be slow to run, not to read
	for (unsigned i = 0; i < MANY; i++)
		fences[i] = MTLDevice_newFence(0);
	printf(", %u times for 30000 creates\n", mac_ring_waits - slept);
	check(mac_ring_waits == slept, "slept for room while the Mac reads");
	mac_build_ms = 0;
}

// More than three quarters of the ring, unread. The next record waits for room.
static obj_handle_t fences[196608 / sizeof(struct kosm_create_sync) + 1];
static void fill_the_ring(void)
{
	mac_check_quiet();
	mac_blocked = GetTickCount64() + 1000000;
	for (unsigned i = 0; i < sizeof(fences) / sizeof(fences[0]); i++)
		fences[i] = MTLDevice_newFence(0);
}

// Recording writes nothing to the ring, and does not wait for it. What does
// finds room without a sleep when the Mac reads again.
static void little_room(void)
{
	static uint8_t bytes[256];
	struct wmtcmd_compute_setbytes set = { .type = WMTComputeCommandSetBytes, .bytes = { bytes }, .length = 256 };

	NSObject_release(new_buffer(1000, false));
	NSObject_release(commit(0));	// has the memory for the next ones
	fill_the_ring();
	obj_handle_t pool = NSAutoreleasePool_alloc_init(), cb = MTLCommandQueue_commandBuffer(queue);
	unsigned slept = mac_ring_waits;

	begin();
	obj_handle_t enc = MTLCommandBuffer_computeCommandEncoder(cb, false);

	at_once("beginning commands");
	MTLComputeCommandEncoder_encodeCommands(enc, (const void *)&set);
	at_once("recording bytes");
	check(mac_ring_waits == slept, "recording waited for the ring");
	stand_in_patience = 500;
	mac_blocked = 0;
	NSObject_release(MTLDevice_newFence(0));
	check(mac_ring_waits == slept, "slept although the Mac reads");
	MTLCommandEncoder_endEncoding(enc);
	MTLCommandBuffer_commit(cb);
	NSObject_release(pool);
}

// Without a commit, which tells the Mac of everything.
static void told_without_a_commit(void)
{
	unsigned libraries, regions;
	obj_handle_t t;

	NSObject_release(commit(0));
	mac_check_quiet();
	libraries = mac_libraries;
	new_pipeline(1000, 1);
	for (unsigned i = 0; i < 2000; i++)
		NSObject_release(MTLDevice_newFence(0));
	for (int i = 0; i < 100 && mac_libraries == libraries; i++)
		Sleep(100);
	check(mac_libraries != libraries, "a long row of records and the Mac not told");
	regions = mac_regions;
	t = texture_over_bytes(5u << 20);
	NSObject_release(t);
	for (int i = 0; i < 100 && mac_regions != regions; i++) {
		EnterCriticalSection(&lock);
		wm_kosm_reap();
		LeaveCriticalSection(&lock);
		Sleep(100);
	}
	check(mac_regions == regions, "memory waits for a texture the Mac was not told of");
	// The ring has no room to tell of the texture, but nothing of what is in
	// it is about things that go.
	t = texture_over_bytes(5u << 20);
	fill_the_ring();
	NSObject_release(t);
	check(!mac_faults, "memory went before its texture");
	mac_blocked = 0;
}

// The process ends during a build: the other threads are gone, one of them
// with the lock.
static _Atomic bool taken;
static void *gone_with_the_lock(void *unused)
{
	EnterCriticalSection(&lock);
	taken = true;
	for (;;)
		sleep(10);
	return unused;
}

static void process_that_ends(void)
{
	obj_handle_t b = new_buffer(1000, false), cb;

	begin_build();
	cb = commit(0);
	pthread_detach(start(gone_with_the_lock, NULL));
	while (!taken)
		Sleep(10);
	process_ends = true;
	alarm(10);
	begin();
	NSObject_release(b);
	within(20000, "letting go of the last things");
	MTLCommandBuffer_waitUntilCompleted(cb);
	within(20000, "a wait for the GPU");
}

// Everything at once, against a Mac that is slow by turns.
static uint32_t next(uint32_t *s) { return *s = *s * 1664525u + 1013904223u, *s >> 8; }

static struct pvg_rt_geometry geometry = { .input = 0x100000, .stride = 12, .vertices = 30, .format = PVG_RT_R32G32B32_FLOAT };

static void build_structures(uint32_t *seed, obj_handle_t buffer, uint64_t gpu)
{
	obj_handle_t pool = NSAutoreleasePool_alloc_init();
	obj_handle_t cb = MTLCommandQueue_commandBuffer(queue);
	obj_handle_t enc = MTLCommandBuffer_computeCommandEncoder(cb, false);

	for (unsigned i = 0; i < 4; i++) {
		uint64_t at = gpu + (next(seed) % 8) * 65536, other = gpu + (8 + next(seed) % 8) * 65536;
		struct pvg_rt_geometry g = geometry;

		g.vertices = 3 * (1 + next(seed) % 4 * 40);	// another size replaces the structure
		struct pvg_rt_command c = {
			.type = PVG_RT_COMMAND, .operation = PVG_RT_BUILD, .dst = at, .scratch = 0x200000,
			.dst_buffer = buffer, .src_buffer = buffer,
			.inputs = { .count = 1, .geometries = &g },
		};
		struct pvg_rt_command copy = { .type = PVG_RT_COMMAND, .operation = PVG_RT_CLONE, .src = at, .dst = other,
					       .dst_buffer = buffer, .src_buffer = buffer };

		MTLComputeCommandEncoder_encodeCommands(enc, (const void *)&c);
		MTLComputeCommandEncoder_encodeCommands(enc, (const void *)&copy);
	}
	MTLCommandEncoder_endEncoding(enc);
	MTLCommandBuffer_commit(cb);
	NSObject_release(pool);
}

static obj_handle_t shared_as;
static uint64_t shared_gpu;
static _Atomic bool stop;

static void *any_work(void *arg)
{
	uint32_t seed = (uint32_t)(uintptr_t)arg * 7919;
	obj_handle_t held[64] = {0};

	for (unsigned i = 0; !stop && !bad; i++) {
		obj_handle_t *h = &held[next(&seed) % 64];

		if (*h)
			NSObject_release(*h);
		*h = 0;
		switch (next(&seed) % 13) {
		case 0: check(new_pipeline(1 + next(&seed) % 900000, i), "no pipeline"); break;
		case 1: *h = commit(0); break;
		case 2: *h = new_texture(1 + next(&seed) % 64); check(*h, "no texture"); break;
		case 3: *h = new_buffer(1 + next(&seed) % 5000000, true); check(*h, "no private buffer"); break;
		case 4: *h = new_buffer(1 + next(&seed) % 5000000, false); check(*h, "no shared buffer"); break;
		case 5: {
			struct WMTHeapInfo info = { .size = 65536 * (1 + next(&seed) % 100), .options = WMTResourceStorageModePrivate };
			struct WMTBufferInfo b = { .length = 4096 };
			obj_handle_t heap = MTLDevice_newHeap(0, &info);

			check(heap, "no heap");
			*h = heap ? MTLHeap_newBuffer(heap, &b, 65536 * (next(&seed) % 2) % info.size) : 0;
			NSObject_release(heap);
			break;
		}
		case 6: {
			uint8_t pixels[16 * 16 * 4] = {0};
			obj_handle_t t = new_texture(16);

			MTLTexture_replaceRegion(t, (struct WMTOrigin){0}, (struct WMTSize){ 16, 16, 1 }, 0, 0,
						 (struct WMTMemoryPointer){ pixels }, 64, 0);
			NSObject_release(t);
			break;
		}
		case 7: {
			struct pvg_rt_inputs in = { .count = 1, .geometries = &geometry };
			struct pvg_rt_geometry g = geometry;
			struct pvg_rt_sizes sizes;

			g.vertices = 3 * (1 + next(&seed) % 2000);
			in.geometries = &g;
			check(RuxnKosmQueryAs2(&in, &sizes), "no sizes");
			break;
		}
		case 8: case 9: build_structures(&seed, shared_as, shared_gpu); break;
		case 10: {
			obj_handle_t cb = commit(0);

			MTLCommandBuffer_waitUntilCompleted(cb);
			check(MTLCommandBuffer_status(cb) == WMTCommandBufferStatusCompleted, "waited, and not done");
			NSObject_release(cb);
			break;
		}
		case 11: *h = texture_over_bytes(1 + next(&seed) % 6000000); break;
		default: MTLSharedEvent_signalValue(event, i); MTLSharedEvent_signaledValue(event); break;
		}
	}
	for (unsigned i = 0; i < 64; i++)
		if (held[i])
			NSObject_release(held[i]);
	return NULL;
}

static void everything_at_once(void)
{
	struct WMTBufferInfo info = { .length = 1u << 20, .options = WMTResourceStorageModePrivate };
	uint32_t seed = 3;
	pthread_t t[6];

	shared_as = MTLDevice_newBuffer(0, &info);
	shared_gpu = info.gpu_address + (-info.gpu_address & 255);
	check(RuxnKosmHasRaytracing(), "no ray tracing");
	for (uintptr_t i = 0; i < 6; i++)
		t[i] = start(any_work, (void *)(i + 1));
	uint64_t end = GetTickCount64() + 6000 * stand_in_scale;

	while (GetTickCount64() < end && !bad) {
		mac_build_ms = next(&seed) % 3 ? 0 : next(&seed) % 2000;
		mac_map_ms = next(&seed) % 1000;
		if (!(next(&seed) % 4))
			mac_blocked = GetTickCount64() + next(&seed) % 2000;
		Sleep(500);
	}
	stop = true;
	mac_build_ms = 0;
	for (int i = 0; i < 6; i++)
		pthread_join(t[i], NULL);
	printf("     %u commits, %u libraries\n", (unsigned)mac_commits, (unsigned)mac_libraries);
}

#include "lock_wait_memory.inc"

// A view that cannot be kept for want of handles, while another thread took the
// kept one of the same place: that stays.
static struct { obj_handle_t h; uint64_t gpu; } heaps[2];
static void *view_too_many(void *unused)
{
	struct WMTBufferInfo b = { .length = 4096 };

	check(!MTLHeap_newBuffer(heaps[0].h, &b, 0), "more handles than there are");
	return unused;
}

static void view_that_fails(void)
{
	struct WMTHeapInfo info = { .size = 1u << 20, .options = WMTResourceStorageModePrivate };
	struct WMTBufferInfo b = { .length = 16384 };
	static obj_handle_t fill[MOST_OBJECTS];
	unsigned n = 0;

	heaps[0].h = MTLDevice_newHeap(0, &info);
	NSObject_release(MTLHeap_newBuffer(heaps[0].h, &b, 0));
	mac_check_quiet();
	mac_blocked = GetTickCount64() + 8000;
	pthread_t t = start(view_too_many, NULL);

	Sleep(1000);
	obj_handle_t kept = MTLHeap_newBuffer(heaps[0].h, &b, 0);

	EnterCriticalSection(&lock);
	while (n < MOST_OBJECTS && (fill[n] = new_object(K_RESIDENCY_SET)))
		n++;
	LeaveCriticalSection(&lock);
	pthread_join(t, NULL);
	while (n)
		NSObject_release(fill[--n]);
	NSObject_release(kept);
	mac_check_quiet();
	mac_blocked = GetTickCount64() + 8000;
	begin();
	NSObject_release(MTLHeap_newBuffer(heaps[0].h, &b, 0));
	at_once("the kept view");
	log_failed = 0;	// the handles
}

// Threads that build and copy over each other's structures.
static void *structures(void *arg)
{
	uint32_t seed = (uint32_t)(uintptr_t)arg * 7919;

	for (unsigned i = 0; i < 750 && !bad; i++)
		build_structures(&seed, shared_as, shared_gpu);
	return NULL;
}

static _Atomic bool building;
static void *build_one(void *unused)
{
	uint32_t seed = 1;

	building = true;
	build_structures(&seed, shared_as, shared_gpu);
	return unused;
}

// A build needs new shared memory in the middle, with the lock taken twice.
static void build_needs_memory(void)
{
	struct WMTBufferInfo info = { .length = 2u << 20, .options = WMTResourceStorageModePrivate };
	obj_handle_t fill[64];
	uint32_t seed = 1;
	unsigned n = 0, regions;

	shared_as = MTLDevice_newBuffer(0, &info);
	shared_gpu = info.gpu_address + (-info.gpu_address & 255);
	check(RuxnKosmHasRaytracing(), "no ray tracing");
	build_structures(&seed, shared_as, shared_gpu);
	mac_check_quiet();
	NSObject_release(commit(0));
	mac_check_quiet();
	regions = mac_regions;
	for (uint64_t size = 4u << 20; size >= 256; size /= 2)	// what is left of the shared memory
		while (n < 64) {
			obj_handle_t b = new_buffer(size, false);

			if (mac_regions != regions) {	// it was full: that new one goes
				NSObject_release(b);
				for (unsigned i = 0; i < 20 && mac_regions != regions; i++) {
					NSObject_release(commit(0));
					mac_check_quiet();
					Sleep(300);
				}
				break;
			}
			fill[n++] = b;
		}
	check(mac_regions == regions, "the new memory stays");
	mac_blocked = GetTickCount64() + 8000;
	pthread_t t = start(build_one, NULL);

	while (!building)
		Sleep(10);
	Sleep(1000);
	begin();
	NSObject_release(MTLDevice_newFence(0));
	at_once("a fence beside a build that needs memory");
	pthread_join(t, NULL);
	while (n)
		NSObject_release(fill[--n]);
}

static void structures_replaced(void)
{
	struct WMTBufferInfo info = { .length = 2u << 20, .options = WMTResourceStorageModePrivate };
	pthread_t t[AT_ONCE];

	shared_as = MTLDevice_newBuffer(0, &info);
	shared_gpu = info.gpu_address + (-info.gpu_address & 255);
	check(RuxnKosmHasRaytracing(), "no ray tracing");
	for (uintptr_t i = 0; i < AT_ONCE; i++)
		t[i] = start(structures, (void *)(i + 1 + half * AT_ONCE));
	for (unsigned i = 0; i < AT_ONCE; i++)
		pthread_join(t[i], NULL);
}

// Views kept for later, of two heaps whose places share an entry of the table.
static void *views(void *arg)
{
	uint32_t seed = (uint32_t)(uintptr_t)arg * 7919;
	uint64_t apart = ((heaps[0].gpu >> 32) - (heaps[1].gpu >> 32)) * 2654435761u;

	for (unsigned i = 0; i < 10000 && !bad; i++) {
		unsigned n = next(&seed) % 2;
		uint64_t at = ((next(&seed) % 2 + n * apart) & 1023) * 65536;
		struct WMTBufferInfo b = { .length = 4096 << next(&seed) % 2 };
		obj_handle_t v = MTLHeap_newBuffer(heaps[n].h, &b, at);

		check(v && b.gpu_address == heaps[n].gpu + at, "a view of another place");
		NSObject_release(v);
	}
	return NULL;
}

static void views_kept(void)
{
	pthread_t t[AT_ONCE];

	for (int i = 0; i < 2; i++) {
		struct WMTHeapInfo info = { .size = 1024 * 65536 + 65536, .options = WMTResourceStorageModePrivate };
		struct WMTBufferInfo whole = { .length = info.size };

		heaps[i].h = MTLDevice_newHeap(0, &info);
		NSObject_release(MTLHeap_newBuffer(heaps[i].h, &whole, 0));
		heaps[i].gpu = whole.gpu_address;
	}
	for (uintptr_t i = 0; i < AT_ONCE; i++)
		t[i] = start(views, (void *)(i + 1 + half * AT_ONCE));
	for (unsigned i = 0; i < AT_ONCE; i++)
		pthread_join(t[i], NULL);
}

int main(int argc, char **argv)
{
	static const struct { const char *name; void (*run)(void); bool lost; const char *keep; unsigned half; } scenes[] = {
		{ "120 s of a build, shaders pile up behind it", shaders_behind_a_build },
		{ "120 s of a build, a texture is read", readback_behind_a_build },
		{ "120 s of a build, 12000 textures go", much_freed_behind_a_build },
		{ "the Mac reads nothing for 60 s", creates_wait_for_a_busy_mac },
		{ "large memory takes 60 s", large_memory },
		{ "large memory never comes", large_memory_never, true },
		{ "a full ring for 60 s", full_ring },
		{ "the Mac's helper hangs", mac_that_hangs, true },
		{ "libraries larger than the staging ring", large_libraries },
		{ "threads that need new shared memory at once", slabs_at_once },
		{ "threads that need new private memory at once", private_slabs_at_once },
		{ "one of many threads makes what all need", one_makes_it },
		{ "the same for what the driver itself needs", one_makes_the_drivers_own },
		{ "threads that replace each other's structures", structures_replaced },
		{ "a structure's build needs new memory", build_needs_memory },
		{ "the same, second half", structures_replaced, false, NULL, 1 },
		{ "views of two heaps in one place of the table", views_kept, false, "2" },
		{ "the same, second half", views_kept, false, "2", 1 },
		{ "textures over bytes that go with them", textures_over_bytes },
		{ "commands thrown away between a texture and its bytes", commands_thrown_away },
		{ "nothing goes when the GPU is lost", nothing_goes_when_lost, true },
		{ "much goes and much comes during a build", much_goes_and_comes },
		{ "a view that fails beside a kept one", view_that_fails, false, "2" },
		{ "answers for new memory are lost", answers_lost, true },
		{ "memory that never fits", memory_that_never_fits },
		{ "little room in the ring", little_room },
		{ "the Mac is told without a commit", told_without_a_commit },
		{ "a game that runs on", steady_game },
		{ "the process ends during a build", process_that_ends, true },
		{ "everything at once", everything_at_once },
		{ "placeholder events outside the object lock", placeholders_bound },
		{ "Flush1 names the encoder's signal", flush_events },
		{ "only tessellation draws count as omissions", patch_draws },
	};
	int failed = 0, only = argc > 1 ? atoi(argv[1]) : -1;

	setvbuf(stdout, NULL, _IOLBF, 0);
	for (int i = 0; i < (int)(sizeof(scenes) / sizeof(scenes[0])); i++) {
		int status;

		if (only >= 0 && i != only)
			continue;
		pid_t child = fork();
		if (!child) {
			alarm(60);
			if (scenes[i].keep)
				setenv("RUXN_PLACED_BUFFERS", scenes[i].keep, 1);
			setenv("RUXN_HEAP_POOL", "1", 1);
			half = scenes[i].half;
			check(!wm_kosm_region_alloc_guest(65536, false, false, NULL, NULL, NULL, NULL), "memory before there is a Mac");
			mac_start();
			queue = MTLDevice_newCommandQueue(0, 64);
			event = MTLDevice_newSharedEvent(0);
			scenes[i].run();
			if (!scenes[i].lost && !bad) {
				mac_check_quiet();
				check(!log_failed, "a failure in the log");
			}
			check(!mac_faults, "the Mac was told nonsense");
			_exit(bad != 0);
		}
		waitpid(child, &status, 0);
		printf("%s %s%s\n", status ? "FAIL" : "ok  ", scenes[i].name, WIFSIGNALED(status) ? ": stopped" : "");
		failed += status != 0;
	}
	printf("lock_wait_test: %s\n", failed ? "FAIL" : "PASS");
	return failed != 0;
}
