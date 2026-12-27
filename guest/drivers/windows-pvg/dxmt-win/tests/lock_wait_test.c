// SPDX-License-Identifier: MIT
// Run by tests/lock-wait.sh. Winemetal has one lock. A thread that waits for
// the Mac, which can take as long as a pipeline build, must not keep it: the
// others read fences, make resources, free them and commit. And a create must
// not fail because the Mac is busy.
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "wm_kosm_enc_priv.h"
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

static void *new_large(void *arg)
{
	obj_handle_t b = new_buffer(20u << 20, false);

	check(!b == !arg, arg ? "no large buffer" : "a buffer of a Mac that hangs");
	NSObject_release(b);
	return NULL;
}

// The Mac maps large memory on a thread of its own, and seems idle.
static void large_memory(void)
{
	NSObject_release(new_buffer(1000, false));	// its memory is large, too, and stays
	NSObject_release(commit(0));
	mac_check_quiet();
	mac_map_ms = 60000;
	uint64_t start_ms = GetTickCount64();
	pthread_t t = start(new_large, (void *)1);

	Sleep(2000);
	begin();
	for (unsigned i = 0; i < 8 && !bad; i++) {
		MTLSharedEvent_signaledValue(event);
		at_once("reading a fence");
		NSObject_release(new_buffer(100000, false));
		at_once("a small buffer");
		NSObject_release(commit(0));
		at_once("a commit");
		Sleep(500);
	}
	pthread_join(t, NULL);
	check(GetTickCount64() - start_ms >= 60000, "mapped too early");
}

// It never ends: one long wait, and no second one.
static void large_memory_never(void)
{
	mac_check_quiet();
	stand_in_scale = 200;
	mac_map_ms = 100000000;
	uint64_t start_ms = GetTickCount64();

	new_large(NULL);
	check(GetTickCount64() - start_ms >= 600000, "given up early");
	begin();
	new_large(NULL);
	within(20000, "a buffer after that");
	check(RuxnKosmGpuLost(), "not lost");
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

// Both go at once: the bytes only after the Mac heard of the texture, whether
// it reads slowly or the ring has no room to tell it.
static void textures_over_bytes(void)
{
	enum { MANY = 30000 };	// more than the ring has room to tell of at once
	static obj_handle_t fences[MANY], over[2][20];
	unsigned regions;

	NSObject_release(new_buffer(1000, false));	// one piece of shared memory is kept
	NSObject_release(commit(0));
	mac_check_quiet();
	regions = mac_regions;
	for (unsigned i = 0; i < MANY; i++)
		fences[i] = MTLDevice_newFence(0);
	for (unsigned i = 0; i < 40; i++)
		over[i / 20][i % 20] = texture_over_bytes(i % 2 ? 5u << 20 : 4u << 20);
	mac_blocked = GetTickCount64() + 2000;	// the ring has room
	for (unsigned i = 0; i < 20; i++)
		NSObject_release(over[0][i]);
	NSObject_release(commit(0));
	mac_check_quiet();
	begin_build();
	for (unsigned i = 0; i < MANY; i++)
		NSObject_release(fences[i]);
	for (unsigned i = 0; i < 20; i++)
		NSObject_release(over[1][i]);
	mac_check_quiet();
	for (unsigned i = 0; i < 8; i++) {
		NSObject_release(commit(0));
		mac_check_quiet();
		Sleep(300);
	}
	printf("     %u regions, %u before\n", (unsigned)mac_regions, regions);
	check(mac_regions <= regions, "memory not given back");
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
	for (unsigned i = 0; i < MANY; i++)
		fences[i] = MTLDevice_newFence(0);
	printf(", %u times for 30000 creates\n", mac_ring_waits - slept);
	check(mac_ring_waits == slept, "slept for room while the Mac reads");
	mac_build_ms = 0;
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
	begin();
	NSObject_release(b);
	at_once("letting go of the last things");
	MTLCommandBuffer_waitUntilCompleted(cb);
	at_once("a wait for the GPU");
}

// Everything at once, against a Mac that is slow by turns.
static uint32_t next(uint32_t *s) { return *s = *s * 1664525u + 1013904223u, *s >> 8; }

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
		switch (next(&seed) % 10) {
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
			obj_handle_t cb = commit(0);

			MTLCommandBuffer_waitUntilCompleted(cb);
			check(MTLCommandBuffer_status(cb) == WMTCommandBufferStatusCompleted, "waited, and not done");
			NSObject_release(cb);
			break;
		}
		case 8: *h = texture_over_bytes(1 + next(&seed) % 6000000); break;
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
	uint32_t seed = 3;
	pthread_t t[6];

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

// Several threads find no room at the same moment, and all ask for new memory.
enum { AT_ONCE = 6 };
static struct WMTBufferInfo got[4 * AT_ONCE];
static obj_handle_t got_handle[4 * AT_ONCE];

static void *new_memory(void *arg)
{
	uintptr_t i = (uintptr_t)arg;

	got_handle[i] = MTLDevice_newBuffer(0, &got[i]);
	return NULL;
}

static void memory_at_once(bool private)
{
	pthread_t t[AT_ONCE];

	for (unsigned round = 0; round < 3; round++) {
		mac_blocked = GetTickCount64() + 4000;
		for (uintptr_t i = 0; i < AT_ONCE; i++) {
			got[i] = (struct WMTBufferInfo){ .length = private ? 1u << 20 : 4u << 20,
							 .options = private ? WMTResourceStorageModePrivate : 0 };
			t[i] = start(new_memory, (void *)i);
		}
		for (unsigned i = 0; i < AT_ONCE; i++)
			pthread_join(t[i], NULL);
		for (unsigned i = AT_ONCE; i < 4 * AT_ONCE; i++) {
			got[i] = got[0];
			got[i].memory.ptr = NULL;
			new_memory((void *)(uintptr_t)i);
		}
		for (unsigned i = 0; i < 4 * AT_ONCE; i++) {
			check(got_handle[i], "no buffer");
			for (unsigned k = 0; k < i; k++)
				check(got[i].gpu_address >= got[k].gpu_address + got[k].length ||
				      got[k].gpu_address >= got[i].gpu_address + got[i].length, "two buffers in one place");
		}
		for (unsigned i = 0; i < 4 * AT_ONCE; i++)
			NSObject_release(got_handle[i]);
		NSObject_release(commit(0));
		mac_check_quiet();
	}
}

// Many threads that all fit into one piece of new memory: one makes it. Then
// one kind of which there may only be so many.
static void *one_mib(void *arg)
{
	NSObject_release(commit(0));	// needs memory for its commands, too
	return (void *)(uintptr_t)new_buffer(1u << 20, arg);
}

static void *pooled_heap(void *unused)
{
	struct WMTHeapInfo info = { .size = 4u << 20 };

	(void)unused;
	return (void *)(uintptr_t)MTLDevice_newHeap(0, &info);
}

static obj_handle_t no_library;	// asks for the driver's own functions
static void *own_function(void *name)
{
	return (void *)(uintptr_t)MTLLibrary_newFunction(no_library, name);
}

static void *pass_without_targets(void *unused)
{
	struct WMTRenderPassInfo info = { .render_target_width = 128, .render_target_height = 128 };
	obj_handle_t pool = NSAutoreleasePool_alloc_init(), cb = MTLCommandQueue_commandBuffer(queue);
	obj_handle_t enc = MTLCommandBuffer_renderCommandEncoder(cb, &info);

	check(enc, "no pass");
	MTLCommandEncoder_endEncoding(enc);
	MTLCommandBuffer_commit(cb);
	NSObject_release(pool);
	return unused;
}

// The same for the driver's own library, whose bytes wait for room behind a
// build, and for the target of passes that have none.
static void one_makes_the_drivers_own(void)
{
	static char *const names[] = { "dxmt_clear_buffer", "dxmt_clear_buffer", "dxmt_clear_buffer", "dxmt_clear_buffer" };
	obj_handle_t data = DispatchData_alloc_init(0, 0), err = 0;
	pthread_t t[4];

	no_library = MTLDevice_newLibrary(0, data, &err);
	begin_build();
	pthread_t loader = start(load_shaders, NULL);

	Sleep(4000);
	check(!loader_done, "the staging ring did not fill");
	for (int i = 0; i < 4; i++)
		t[i] = start(own_function, names[i]);
	for (int i = 0; i < 4; i++) {
		void *f;

		pthread_join(t[i], &f);
		check(f, "no function of the driver's own");
	}
	pthread_join(loader, NULL);
	mac_check_quiet();
	printf("     %u libraries of the driver's own", mac_libraries - 61);
	check(mac_libraries == 62, "the driver's library made too often");
	unsigned textures = mac_textures;

	mac_blocked = GetTickCount64() + 4000;
	for (int i = 0; i < 4; i++)
		t[i] = start(pass_without_targets, NULL);
	for (int i = 0; i < 4; i++)
		pthread_join(t[i], NULL);
	printf(", %u textures\n", mac_textures - textures);
	check(mac_textures == textures + 1, "a target made too often");
}

static void one_makes_it(void)
{
	static const struct { void *(*make)(void *); void *arg; unsigned threads, regions, heaps; } turns[] = {
		{ one_mib, NULL, 8, 2, 0 }, { one_mib, (void *)1, 8, 0, 1 }, { pooled_heap, NULL, 12, 3, 0 },
	};

	for (unsigned k = 0; k < 3; k++) {
		pthread_t t[12];
		void *made[12];
		unsigned regions = mac_regions, heaps = mac_heaps;

		mac_blocked = GetTickCount64() + 4000;
		for (unsigned i = 0; i < turns[k].threads; i++)
			t[i] = start(turns[k].make, turns[k].arg);
		for (unsigned i = 0; i < turns[k].threads; i++) {
			pthread_join(t[i], &made[i]);
			check(made[i], "no memory");
		}
		printf("     %u threads: %u regions, %u heaps\n", turns[k].threads, mac_regions - regions, mac_heaps - heaps);
		check(mac_regions - regions <= turns[k].regions && mac_heaps - heaps <= turns[k].heaps, "made too often");
		for (unsigned i = 0; i < turns[k].threads; i++)
			NSObject_release((obj_handle_t)(uintptr_t)made[i]);
	}
}

static void slabs_at_once(void) { memory_at_once(false); }
static void private_slabs_at_once(void) { memory_at_once(true); }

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
		{ "threads that need new shared memory at once", slabs_at_once },
		{ "threads that need new private memory at once", private_slabs_at_once },
		{ "one of many threads makes what all need", one_makes_it },
		{ "the same for what the driver itself needs", one_makes_the_drivers_own },
		{ "views of two heaps in one place of the table", views_kept, false, "2" },
		{ "the same, second half", views_kept, false, "2", 1 },
		{ "textures over bytes that go with them", textures_over_bytes },
		{ "much goes and much comes during a build", much_goes_and_comes },
		{ "a view that fails beside a kept one", view_that_fails, false, "2" },
		{ "the process ends during a build", process_that_ends, true },
		{ "everything at once", everything_at_once },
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
