// SPDX-License-Identifier: MIT
// Included by lock_wait_test.c: the scenes about memory, and what lies on it.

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

static void reap(void)
{
	EnterCriticalSection(&lock);
	wm_kosm_reap();
	LeaveCriticalSection(&lock);
}

// Commands that go with the pool.
static obj_handle_t recording(void)
{
	obj_handle_t pool = NSAutoreleasePool_alloc_init();

	MTLCommandEncoder_endEncoding(MTLCommandBuffer_computeCommandEncoder(MTLCommandQueue_commandBuffer(queue), false));
	return pool;
}

// The texture goes while commands are recorded, the bytes after those were
// thrown away: no commit comes that the texture waited for.
static void commands_thrown_away(void)
{
	obj_handle_t fill[4];

	for (int i = 0; i < 4; i++)	// the next 4 MiB lie alone in new memory
		fill[i] = new_buffer(4u << 20, false);
	NSObject_release(commit(0));
	mac_check_quiet();
	unsigned regions = mac_regions;

	for (unsigned size = 4; size <= 5; size++) {	// shared with others, and its own
		struct WMTTextureInfo info = texture_info(64);
		obj_handle_t bytes = new_buffer(size << 20, false), t;

		info.type = WMTTextureTypeTextureBuffer;
		info.height = 1;
		t = MTLBuffer_newTexture(bytes, &info, 0, 256);
		check(t && mac_regions == regions + 1, "no texture over new memory");
		obj_handle_t pool = recording();
		unsigned gone = mac_destroyed;

		NSObject_release(t);
		reap();
		mac_check_quiet();
		check(mac_destroyed == gone, "a texture went that commands being recorded may use");
		NSObject_release(pool);
		NSObject_release(bytes);
		pool = recording();	// others, before anybody clears up
		for (int i = 0; i < 3; i++) {
			reap();
			Sleep(300);
		}
		check(!mac_faults, "memory went before its texture");
		NSObject_release(pool);
		for (int i = 0; i < 4; i++) {
			NSObject_release(commit(0));
			mac_check_quiet();
			Sleep(300);
		}
		check(mac_regions == regions, "memory not given back");
	}
	// Then much comes and goes without any commit, as while a level loads.
	unsigned most = 0;
	obj_handle_t pool = recording(), fence = MTLDevice_newFence(0);

	NSObject_release(fence);
	NSObject_release(pool);
	for (int i = 0; i < 40; i++) {
		NSObject_release(texture_over_bytes(5u << 20));
		Sleep(100);
		most = mac_regions > most ? mac_regions : most;
	}
	check(most <= regions + 3, "memory waits for a commit that does not come");
	for (int i = 0; i < 4; i++)
		NSObject_release(fill[i]);
}

// The GPU hangs while the Mac reads on, with more to tell it than there is
// room for. Nothing is told any more, so nothing may be taken from under it.
static void nothing_goes_when_lost(void)
{
	enum { MANY = 40000 };
	static obj_handle_t fences[MANY];

	NSObject_release(commit(0));
	for (unsigned i = 0; i < MANY; i++)
		fences[i] = MTLDevice_newFence(0);
	obj_handle_t own = texture_over_bytes(5u << 20), shared = texture_over_bytes(4u << 20);

	mac_check_quiet();
	stand_in_scale = 200;
	mac_blocked = GetTickCount64() + 5000;
	for (unsigned i = 0; i < MANY; i++)
		NSObject_release(fences[i]);
	NSObject_release(own);
	NSObject_release(shared);
	mac_gpu_hangs = true;
	NSObject_release(commit(0));
	while (!RuxnKosmGpuLost())
		Sleep(200);
	unsigned regions = mac_regions, asked = mac_region_asks;

	for (int i = 0; i < 3; i++) {
		reap();
		Sleep(300);
	}
	check(mac_regions == regions, "memory given back behind the Mac's back");
	for (int i = 0; i < 5; i++)
		check(!new_buffer(20u << 20, false), "memory of a lost device");
	check(mac_region_asks == asked, "the kernel was asked for memory nobody maps");
}

// An answer is lost. Short waits, as the Mac sleeps, also for memory it maps at
// once but that is not shared. And many threads fail with the first, not each
// after a wait of its own.
static void *stream_memory(void *unused)
{
	obj_handle_t pool = NSAutoreleasePool_alloc_init();

	MTLCommandBuffer_computeCommandEncoder(MTLCommandQueue_commandBuffer(queue), false);
	NSObject_release(pool);
	return unused;
}

static void answers_lost(void)
{
	pthread_t t[AT_ONCE];

	mac_check_quiet();
	mac_forgets = true;
	begin();
	check(!new_buffer(7u << 20, false), "memory without an answer");
	within(24000, "7 MiB of its own");	// 8 s, and time for the stand-in
	for (int i = 0; i < AT_ONCE; i++)
		t[i] = start(stream_memory, NULL);
	for (int i = 0; i < AT_ONCE; i++)
		pthread_join(t[i], NULL);
	within(24000, "threads that need the same");	// 48 s in turn
	check(!RuxnKosmGpuLost(), "lost for one answer");
	mac_forgets = false;
	stream_memory(NULL);	// the next one tries again
	unsigned failed = log_failed;

	stream_memory(NULL);
	check(log_failed == failed, "no memory although the Mac answers");
}

// As large as a whole piece of shared memory and aligned to 64 KiB, which the
// piece itself is not: a 32-bit program's buffers of 4 MiB are so.
static void memory_that_never_fits(void)
{
	struct wm_kosm_slab *slab;
	uint32_t region, offset, size;
	uint64_t gpu;
	void *va;
	unsigned asked;

	NSObject_release(new_buffer(1000, false));
	asked = mac_region_asks;
	for (int i = 0; i < 5; i++) {
		EnterCriticalSection(&lock);
		check(!wm_kosm_shared_alloc(wm_kosm_slab_bytes(), 256, true, &slab, &region, &offset, &size, &gpu, &va),
		      "more than fits");
		LeaveCriticalSection(&lock);
	}
	check(mac_region_asks == asked, "memory made that nobody can use");
}

// A game that runs on: each frame a commit, an object that goes, and 5 MiB that
// go while the next are made. A level's memory has just become free. All of it
// comes back meanwhile, not only once the game rests.
static void steady_game(void)
{
	enum { FRAMES = 400 };
	obj_handle_t level[12], buffer = 0, fence = 0, last = 0;
	unsigned before, most = 0;

	NSObject_release(new_buffer(1000, false));
	NSObject_release(commit(0));
	mac_check_quiet();
	before = mac_regions;
	for (int i = 0; i < 12; i++) {
		struct WMTHeapInfo heap = { .size = 4u << 20 };

		level[i] = i < 8 ? new_buffer(4u << 20, false) : i < 10 ? texture_over_bytes(4u << 20) : MTLDevice_newHeap(0, &heap);
	}
	for (int i = 0; i < 12; i++)
		NSObject_release(level[i]);
	for (unsigned frame = 0; frame < FRAMES; frame++) {
		obj_handle_t cb = commit(0), old = buffer;

		buffer = frame & 1 ? texture_over_bytes(5u << 20) : new_buffer(5u << 20, false);
		NSObject_release(old);
		NSObject_release(fence);
		fence = MTLDevice_newFence(0);
		if (last)	// as a program does, by its fence
			while (MTLCommandBuffer_status(last) != WMTCommandBufferStatusCompleted)
				Sleep(1);
		NSObject_release(last);
		last = cb;
		Sleep(16);
		if (frame > FRAMES / 2 && mac_regions > most)
			most = mac_regions;
	}
	printf("     %u regions before, at most %u in the second half\n", before, most);
	check(most <= before + 5, "memory of a game that runs on stays");
	NSObject_release(last);
	NSObject_release(buffer);
	NSObject_release(fence);
}
