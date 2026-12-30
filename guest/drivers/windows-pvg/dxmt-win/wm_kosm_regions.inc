// SPDX-License-Identifier: MIT
//
// Included by wm_kosm.c: memory of the guest and surfaces that the Mac maps.

// Larger regions the Mac maps on a thread of its own (KH_MAP_MIN there).
#define REGION_AT_ONCE		((8u << 20) - 1)

static bool wait_region_ready(uint32_t reg_id, uint32_t serial, uint64_t size,
			      const struct kosm_region_slot **slot_out)
{
	const struct kosm_region_slot *slot;
	struct wm_reply reply = {0};

	if (!hdr || !reg_id || reg_id >= hdr->regions_count)
		return false;
	slot = (const struct kosm_region_slot *)((const uint8_t *)hdr + hdr->regions_offset) + reg_id;
	*slot_out = slot;
	for (unsigned i = 0; i < 400; i++) {
		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			return true;
		if (!ring_usable())
			return false;
		YieldProcessor();
	}
	while (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) != serial) {
		uint64_t seq = __atomic_load_n(&hdr->values_seq, __ATOMIC_ACQUIRE);

		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			break;
		if (wm_kosm_gpu_lost())
			return false;
		// The request went through the kernel's ring. The helper sleeps
		// only when that is read, and then a small region is there. A
		// large one it still maps, or it is busy, maybe for another program.
		bool due = size <= REGION_AT_ONCE && __atomic_load_n(&dp->helper_sleeping, __ATOMIC_ACQUIRE);

		if (wm_reply_late(&reply, GetTickCount64(), due, wm_kosm_timeout_ms())) {
			if (reply.busy_ms >= WM_HELPER_LIMIT_MS)
				__atomic_store_n(&gpu_lost, 1, __ATOMIC_RELEASE);
			pvg_log("FAILED: kosm wait_region_ready reg=%u: no answer, the Mac idle for %llu ms and busy for %llu ms",
				reg_id, (unsigned long long)reply.due_ms, (unsigned long long)reply.busy_ms);
			return false;
		}
		if (!sleep_for(KOSM_WAIT_VALUE, seq, 1000))
			return false;
	}
	return true;
}

// Asks the kernel for a region and waits for the Mac to have it, with the lock
// let go for the wait. The region is given back when that fails.
static bool region_new(struct ruxnwddm_escape_kosm_region *reg, const char *what, uint64_t *gpu_base)
{
	const struct kosm_region_slot *slot = NULL;
	struct ruxnwddm_escape_kosm_region_free rf;
	LONG st = 0;

	// The kernel would pin memory that a hung helper never lets go of.
	if (!ring_usable())
		return false;
	if (!pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_REGION, reg, sizeof(*reg), &st)) {
		pvg_log("FAILED: kosm region %s (%llu bytes, handle=%lu token=%016llx): status 0x%08lx", what,
			(unsigned long long)reg->size, (unsigned long)reg->surface_handle,
			(unsigned long long)reg->surface_token, (unsigned long)st);
		return false;
	}
	uint64_t size = reg->kind == KOSM_REGION_GUEST ? reg->size : 0;
	unsigned held = wm_kosm_let_go();
	bool ok = wait_region_ready(reg->region, reg->serial, size, &slot);

	wm_kosm_take_again(held);
	if (ok && slot->status == KOSM_ERR_NONE) {
		*gpu_base = slot->gpu_base;
		return true;
	}
	pvg_log("FAILED: kosm region %u (%s) host status %u", reg->region, what, ok ? slot->status : 999u);
	memset(&rf, 0, sizeof(rf));
	rf.region = reg->region;
	rf.serial = reg->serial;
	pvg_kmt_kosm_escape(RUXNWDDM_ESCAPE_KOSM_REGION_FREE, &rf, sizeof(rf), NULL);
	return false;
}

bool wm_kosm_region_alloc_guest(uint64_t size, bool wc, bool streams,
				uint32_t *region_out, uint32_t *serial_out,
				uint64_t *gpu_base_out, void **va_out)
{
	struct ruxnwddm_escape_kosm_region reg;
	uint64_t gpu_base = 0;

	if (connected)
		wm_kosm_reap();	// first take back what is free by now
	memset(&reg, 0, sizeof(reg));
	reg.size = align_up_u64(size ? size : KOSM_HOST_PAGE, KOSM_HOST_PAGE);
	reg.kind = KOSM_REGION_GUEST;
	reg.flags = (wc ? KOSM_REGION_WRITE_COMBINED : 0u) |
		    (streams ? KOSM_REGION_STREAMS : 0u);
	if (!region_new(&reg, "guest", &gpu_base))
		return false;
	if (region_out)
		*region_out = reg.region;
	if (serial_out)
		*serial_out = reg.serial;
	if (gpu_base_out)
		*gpu_base_out = gpu_base;
	if (va_out)
		*va_out = (void *)(uintptr_t)reg.user_va;
	return true;
}

static bool region_open_surface(bool imported, ULONG surface_handle, ULONG64 token,
				uint32_t pixel_format, uint32_t *region_out,
				uint32_t *serial_out, uint32_t *w_out,
				uint32_t *h_out, uint32_t *pitch_out)
{
	struct ruxnwddm_escape_kosm_region reg;
	uint32_t rflags = 0, rhandle = 0;
	uint64_t rtoken = 0, gpu_base = 0;

	memset(&reg, 0, sizeof(reg));
	reg.kind = KOSM_REGION_SURFACE;
	reg.surface_format = pixel_format;
	wm_kosm_fill_surface_region_flags(imported, (uint32_t)surface_handle, (uint64_t)token,
					  &rflags, &rhandle, &rtoken);
	reg.flags = rflags;
	reg.surface_handle = rhandle;
	reg.surface_token = rtoken;
	if (!region_new(&reg, imported ? "surface import" : "surface own", &gpu_base))
		return false;
	*region_out = reg.region;
	*serial_out = reg.serial;
	*w_out = reg.width;
	*h_out = reg.height;
	*pitch_out = reg.pitch;
	return true;
}

bool wm_kosm_region_own_surface(ULONG surface_handle, uint32_t pixel_format,
				uint32_t *region_out, uint32_t *serial_out,
				uint32_t *w_out, uint32_t *h_out, uint32_t *pitch_out)
{
	return region_open_surface(false, surface_handle, 0, pixel_format,
				   region_out, serial_out, w_out, h_out, pitch_out);
}

bool wm_kosm_region_import_surface(ULONG64 token, uint32_t pixel_format,
				   uint32_t *region_out, uint32_t *serial_out,
				   uint32_t *w_out, uint32_t *h_out, uint32_t *pitch_out)
{
	return region_open_surface(true, 0, token, pixel_format,
				   region_out, serial_out, w_out, h_out, pitch_out);
}
