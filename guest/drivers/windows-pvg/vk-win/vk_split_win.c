// SPDX-License-Identifier: MIT
//
// Windows guest Kosmodrom Host Split-ICD Vulkan transport over ruxnwddm's
// D3DKMTEscape ABI (ruxnwddm_escape.h). Dynamically loads gdi32.dll so
// ARM64, ARM64EC, x64, and x86 WoW64 processes share one zero-extra-dep path.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "ruxnwddm_escape.h"
#include "vk_split_win.h"

typedef LONG NTSTATUS;
typedef UINT D3DKMT_HANDLE;

#define KVK_WIN_REPLY_BYTES	(256u << 10)
#define KVK_WIN_MAX_ADAPTERS	16u
#define KVK_STATUS_TIMEOUT	((NTSTATUS)0x00000102L)
#define KVK_SPIN_ITERS		400u
#define KVK_ROOM_SPIN_ITERS	200u
#define KVK_WAIT_SLICE_MS	1000u

KOSM_STATIC_ASSERT(sizeof(SRWLOCK) == sizeof(void *), "SRWLOCK fits ring_lock");

typedef struct {
	D3DKMT_HANDLE hAdapter;
	LUID AdapterLuid;
	ULONG NumOfSources;
	BOOL bPrecisePresentRegionsPreferred;
} KMT_ADAPTERINFO;

typedef struct {
	ULONG NumAdapters;
	KMT_ADAPTERINFO *pAdapters;
} KMT_ENUMADAPTERS2;

typedef struct {
	D3DKMT_HANDLE hAdapter;
} KMT_CLOSEADAPTER;

typedef struct {
	union {
		D3DKMT_HANDLE hAdapter;
		VOID *pAdapter;
	};
	UINT Flags;
	D3DKMT_HANDLE hDevice;
	VOID *pCommandBuffer;
	UINT CommandBufferSize;
	VOID *pAllocationList;
	UINT AllocationListSize;
	VOID *pPatchLocationList;
	UINT PatchLocationListSize;
} KMT_CREATEDEVICE;

typedef struct {
	D3DKMT_HANDLE hDevice;
} KMT_DESTROYDEVICE;

typedef struct {
	D3DKMT_HANDLE hAdapter;
	D3DKMT_HANDLE hDevice;
	UINT Type;
	UINT Flags;
	VOID *pPrivateDriverData;
	UINT PrivateDriverDataSize;
	D3DKMT_HANDLE hContext;
} KMT_ESCAPE;

typedef NTSTATUS (WINAPI *PFN_ENUMADAPTERS2)(KMT_ENUMADAPTERS2 *);
typedef NTSTATUS (WINAPI *PFN_CLOSEADAPTER)(const KMT_CLOSEADAPTER *);
typedef NTSTATUS (WINAPI *PFN_CREATEDEVICE)(KMT_CREATEDEVICE *);
typedef NTSTATUS (WINAPI *PFN_DESTROYDEVICE)(const KMT_DESTROYDEVICE *);
typedef NTSTATUS (WINAPI *PFN_ESCAPE)(const KMT_ESCAPE *);

static void set_err(char *err, size_t cap, const char *msg)
{
	if (err && cap)
		snprintf(err, cap, "%s", msg);
}

static inline void ring_lock(struct vk_split_win_ctx *ctx)
{
	AcquireSRWLockExclusive((PSRWLOCK)&ctx->ring_lock);
}

static inline void ring_unlock(struct vk_split_win_ctx *ctx)
{
	ReleaseSRWLockExclusive((PSRWLOCK)&ctx->ring_lock);
}

static inline uint32_t ctx_timeout_ms(const struct vk_split_win_ctx *ctx)
{
	return (ctx && ctx->timeout_ms) ? ctx->timeout_ms : KVK_WIN_TIMEOUT_DEFAULT_MS;
}

static bool kmt_escape_raw(PFN_ESCAPE pEscape, D3DKMT_HANDLE adapter, D3DKMT_HANDLE device,
			   unsigned int cmd, void *buf, unsigned int bytes, NTSTATUS *st_out)
{
	struct ruxnwddm_escape_header *hdr = buf;
	KMT_ESCAPE esc;
	NTSTATUS st;

	if (!pEscape || !hdr || bytes < sizeof(*hdr))
		return false;
	hdr->magic = RUXNWDDM_ESCAPE_MAGIC;
	hdr->version = RUXNWDDM_ESCAPE_VERSION;
	hdr->command = cmd;
	hdr->status = 0;
	memset(&esc, 0, sizeof(esc));
	esc.hAdapter = adapter;
	esc.hDevice = device;
	esc.pPrivateDriverData = buf;
	esc.PrivateDriverDataSize = bytes;
	st = pEscape(&esc);
	if (st_out)
		*st_out = st < 0 ? st : (NTSTATUS)hdr->status;
	return st >= 0 && (NTSTATUS)hdr->status >= 0;
}

static bool kmt_escape_ctx(const struct vk_split_win_ctx *ctx, unsigned int cmd,
			   void *buf, unsigned int bytes, NTSTATUS *st_out)
{
	if (!ctx || !ctx->pfn_escape)
		return false;
	return kmt_escape_raw((PFN_ESCAPE)ctx->pfn_escape, ctx->adapter, ctx->device,
			      cmd, buf, bytes, st_out);
}

static void vk_split_win_publish_locked(struct vk_split_win_ctx *ctx, bool force_bell)
{
	uint64_t head;

	if (!ctx || !ctx->hdr)
		return;
	head = ctx->ring_head;
	if (head == ctx->published_head && !force_bell)
		return;
	ctx->published_head = head;
	__atomic_store_n(&ctx->hdr->ring_head, head, __ATOMIC_RELEASE);
	__atomic_thread_fence(__ATOMIC_SEQ_CST);
	if (!vk_split_should_ring_doorbell(ctx->dp, ctx->hdr, ctx->vk_split_active))
		return;
	if (ctx->doorbell) {
		*ctx->doorbell = 1u;
	} else {
		struct ruxnwddm_escape_kosm_doorbell db;
		memset(&db, 0, sizeof(db));
		kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_DOORBELL, &db, sizeof(db), NULL);
	}
}

void vk_split_win_flush(struct vk_split_win_ctx *ctx)
{
	if (!ctx || !ctx->hdr)
		return;
	ring_lock(ctx);
	vk_split_win_publish_locked(ctx, false);
	ring_unlock(ctx);
}

void vk_split_win_publish(struct vk_split_win_ctx *ctx)
{
	if (!ctx || !ctx->hdr)
		return;
	ring_lock(ctx);
	vk_split_win_publish_locked(ctx, true);
	ring_unlock(ctx);
}

/* Computes total ring bytes needed for `count` records starting at `head`,
 * accounting for KOSM_OP_PAD bytes before any record that wraps ring_size. */
static bool batch_ring_need(uint64_t head, uint32_t ring_size,
			    const uint32_t *sizes, uint32_t count, uint64_t *need_out)
{
	uint64_t pos = head;
	uint64_t total = 0;

	for (uint32_t i = 0; i < count; i++) {
		uint32_t pad = 0;
		uint32_t n = vk_split_ring_need(pos, ring_size, sizes[i], &pad);

		total += n;
		pos += n;
		if (total > (uint64_t)ring_size)
			return false;
	}
	*need_out = total;
	return true;
}

/* Waits unlocked for hdr->ring_tail to reach at least `target`. */
static bool wait_consumed_unlocked(const struct vk_split_win_ctx *ctx, uint64_t target,
				   ULONGLONG start_ms, uint64_t limit_ms, uint64_t *tail_out)
{
	uint64_t tail = 0;

	for (unsigned i = 0; i < KVK_ROOM_SPIN_ITERS; i++) {
		tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
		if (tail >= target) {
			*tail_out = tail;
			return true;
		}
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr))
			return false;
		YieldProcessor();
	}
	for (;;) {
		struct ruxnwddm_escape_kosm_wait w;
		NTSTATUS st = 0;
		uint64_t elapsed, rem_ms;

		tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
		if (tail >= target) {
			*tail_out = tail;
			return true;
		}
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr))
			return false;
		elapsed = GetTickCount64() - start_ms;
		if (elapsed >= limit_ms)
			break;
		rem_ms = limit_ms - elapsed;
		if (rem_ms > KVK_WAIT_SLICE_MS)
			rem_ms = KVK_WAIT_SLICE_MS;
		memset(&w, 0, sizeof(w));
		w.what = KOSM_WAIT_CONSUMED;
		w.value = target;
		w.timeout_ns = (LONGLONG)(rem_ms * 1000000ULL);
		if (!kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st) &&
		    st != KVK_STATUS_TIMEOUT)
			return false;
	}
	tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
	*tail_out = tail;
	return tail >= target;
}

bool vk_split_win_ring_write_batch(struct vk_split_win_ctx *ctx, const void *const *recs,
				   const uint32_t *sizes, uint32_t count, bool publish)
{
	uint64_t raw_sum = 0;
	ULONGLONG start_ms = 0;
	uint64_t limit_ms;

	if (!ctx || !ctx->hdr || !ctx->ring || !ctx->ring_size)
		return false;
	if (!count) {
		if (publish)
			vk_split_win_publish(ctx);
		return true;
	}
	if (!recs || !sizes)
		return false;
	for (uint32_t i = 0; i < count; i++) {
		if (!recs[i] || !sizes[i] || (sizes[i] & 3u) != 0u ||
		    sizes[i] > ctx->ring_size / 2u)
			return false;
		raw_sum += sizes[i];
		if (raw_sum > ctx->ring_size / 2u)
			return false;
	}
	limit_ms = ctx_timeout_ms(ctx);

	for (;;) {
		uint64_t need = 0, target = 0, observed_tail = 0;

		ring_lock(ctx);
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr)) {
			ring_unlock(ctx);
			return false;
		}
		if (!batch_ring_need(ctx->ring_head, ctx->ring_size, sizes, count, &need)) {
			ring_unlock(ctx);
			return false;
		}
		if (!vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need)) {
			ctx->cached_tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
			if (ctx->cached_tail > ctx->ring_head) {
				ring_unlock(ctx);
				return false;
			}
		}
		if (vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need)) {
			for (uint32_t i = 0; i < count; i++) {
				uint32_t pad = 0;

				(void)vk_split_ring_need(ctx->ring_head, ctx->ring_size, sizes[i], &pad);
				if (pad) {
					uint32_t idx = (uint32_t)(ctx->ring_head & ctx->ring_mask);
					*(uint32_t *)(ctx->ring + idx) = KOSM_HDR(KOSM_OP_PAD, 0u, 0u);
					if (pad > 4u)
						memset(ctx->ring + idx + 4u, 0, pad - 4u);
					ctx->ring_head += pad;
				}
				memcpy(ctx->ring + (ctx->ring_head & ctx->ring_mask), recs[i], sizes[i]);
				ctx->ring_head += sizes[i];
			}
			if (publish || vk_split_ring_should_auto_flush(ctx->ring_head,
								       ctx->published_head,
								       ctx->ring_size)) {
				vk_split_win_publish_locked(ctx, false);
			}
			ring_unlock(ctx);
			return true;
		}
		/* Ring is full: publish all queued records and drop ring_lock before waiting
		 * so concurrent publish/wait_value callers never stall behind a kernel wait. */
		vk_split_win_publish_locked(ctx, true);
		target = vk_split_ring_wait_target(ctx->ring_head, ctx->ring_size, need);
		ring_unlock(ctx);

		if (!start_ms)
			start_ms = GetTickCount64();
		if (!wait_consumed_unlocked(ctx, target, start_ms, limit_ms, &observed_tail))
			return false;
		ring_lock(ctx);
		if (observed_tail > ctx->ring_head) {
			ring_unlock(ctx);
			return false;
		}
		if (observed_tail > ctx->cached_tail)
			ctx->cached_tail = observed_tail;
		ring_unlock(ctx);
	}
}

bool vk_split_win_ring_write(struct vk_split_win_ctx *ctx, const void *rec, uint32_t bytes)
{
	return vk_split_win_ring_write_batch(ctx, &rec, &bytes, 1u, false);
}

static bool wait_region_ready(const struct vk_split_win_ctx *ctx, uint32_t reg_id, uint32_t serial)
{
	const struct kosm_region_slot *slot;
	ULONGLONG start_ms;
	uint64_t limit_ms;

	if (!ctx || !ctx->hdr || !ctx->regions || !reg_id || reg_id >= ctx->regions_count)
		return false;
	slot = &ctx->regions[reg_id];
	if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
		return slot->status == KOSM_ERR_NONE;
	for (unsigned i = 0; i < KVK_SPIN_ITERS; i++) {
		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			return slot->status == KOSM_ERR_NONE;
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr))
			return false;
		YieldProcessor();
	}
	start_ms = GetTickCount64();
	limit_ms = ctx_timeout_ms(ctx);
	for (;;) {
		struct ruxnwddm_escape_kosm_wait w;
		NTSTATUS st = 0;
		uint64_t seq, elapsed, rem_ms;

		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			return slot->status == KOSM_ERR_NONE;
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr))
			return false;
		elapsed = GetTickCount64() - start_ms;
		if (elapsed >= limit_ms)
			break;
		rem_ms = limit_ms - elapsed;
		if (rem_ms > KVK_WAIT_SLICE_MS)
			rem_ms = KVK_WAIT_SLICE_MS;
		seq = __atomic_load_n(&ctx->hdr->values_seq, __ATOMIC_ACQUIRE);
		if (__atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial)
			return slot->status == KOSM_ERR_NONE;
		memset(&w, 0, sizeof(w));
		w.what = KOSM_WAIT_VALUE;
		w.value = seq;
		w.timeout_ns = (LONGLONG)(rem_ms * 1000000ULL);
		if (!kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st) &&
		    st != KVK_STATUS_TIMEOUT)
			return false;
	}
	return __atomic_load_n(&slot->serial, __ATOMIC_ACQUIRE) == serial &&
	       slot->status == KOSM_ERR_NONE;
}

bool vk_split_win_wait_value(struct vk_split_win_ctx *ctx, uint32_t slot, uint32_t serial,
			     uint64_t *val_out, uint32_t *status_out)
{
	const struct kosm_value_slot *vs;
	ULONGLONG start_ms;
	uint64_t limit_ms;

	if (!ctx || !ctx->hdr || !ctx->values || slot >= ctx->values_count)
		return false;
	vs = &ctx->values[slot];
	if (__atomic_load_n(&vs->serial, __ATOMIC_ACQUIRE) == serial)
		goto done;
	vk_split_win_publish(ctx);
	for (unsigned i = 0; i < KVK_SPIN_ITERS; i++) {
		if (__atomic_load_n(&vs->serial, __ATOMIC_ACQUIRE) == serial)
			goto done;
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr))
			return false;
		YieldProcessor();
	}
	start_ms = GetTickCount64();
	limit_ms = ctx_timeout_ms(ctx);
	for (;;) {
		struct ruxnwddm_escape_kosm_wait w;
		NTSTATUS st = 0;
		uint64_t seq, elapsed, rem_ms;

		if (__atomic_load_n(&vs->serial, __ATOMIC_ACQUIRE) == serial)
			goto done;
		if (!vk_split_helper_alive(ctx->dp, ctx->hdr))
			return false;
		elapsed = GetTickCount64() - start_ms;
		if (elapsed >= limit_ms)
			break;
		rem_ms = limit_ms - elapsed;
		if (rem_ms > KVK_WAIT_SLICE_MS)
			rem_ms = KVK_WAIT_SLICE_MS;
		/* Sample values_seq strictly BEFORE re-checking vs->serial to avoid lost wakeups. */
		seq = __atomic_load_n(&ctx->hdr->values_seq, __ATOMIC_ACQUIRE);
		if (__atomic_load_n(&vs->serial, __ATOMIC_ACQUIRE) == serial)
			goto done;
		memset(&w, 0, sizeof(w));
		w.what = KOSM_WAIT_VALUE;
		w.value = seq;
		w.timeout_ns = (LONGLONG)(rem_ms * 1000000ULL);
		if (!kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st) &&
		    st != KVK_STATUS_TIMEOUT)
			return false;
	}
	if (__atomic_load_n(&vs->serial, __ATOMIC_ACQUIRE) != serial)
		return false;
done:
	if (val_out)
		*val_out = vs->value;
	if (status_out)
		*status_out = vs->status;
	return true;
}

void vk_split_win_close(struct vk_split_win_ctx *ctx)
{
	HMODULE gdi;

	if (!ctx)
		return;
	gdi = (HMODULE)ctx->gdi32;
	if (gdi && ctx->adapter && ctx->device) {
		if (ctx->reply_region) {
			struct ruxnwddm_escape_kosm_region_free rf;
			memset(&rf, 0, sizeof(rf));
			rf.region = ctx->reply_region;
			rf.serial = ctx->reply_serial;
			kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_REGION_FREE, &rf, sizeof(rf), NULL);
		}
		if (ctx->hdr) {
			struct ruxnwddm_escape_kosm_close cl;
			memset(&cl, 0, sizeof(cl));
			kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_CLOSE, &cl, sizeof(cl), NULL);
		}
		if (ctx->pfn_destroy_device) {
			KMT_DESTROYDEVICE dd = { ctx->device };
			((PFN_DESTROYDEVICE)ctx->pfn_destroy_device)(&dd);
		}
	}
	if (gdi && ctx->adapter && ctx->pfn_close_adapter) {
		KMT_CLOSEADAPTER ca = { ctx->adapter };
		((PFN_CLOSEADAPTER)ctx->pfn_close_adapter)(&ca);
	}
	if (gdi)
		FreeLibrary(gdi);
	memset(ctx, 0, sizeof(*ctx));
}

bool vk_split_win_open(struct vk_split_win_ctx *ctx, char *err, size_t err_cap)
{
	HMODULE gdi;
	PFN_ENUMADAPTERS2 pEnum;
	PFN_CLOSEADAPTER pClose;
	PFN_CREATEDEVICE pCreateDev;
	PFN_DESTROYDEVICE pDestroy;
	PFN_ESCAPE pEscape;
	KMT_ADAPTERINFO infos[KVK_WIN_MAX_ADAPTERS];
	KMT_ENUMADAPTERS2 ea;
	D3DKMT_HANDLE chosen = 0;
	char timeout_buf[32];
	DWORD timeout_len;

	if (!ctx)
		return false;
	memset(ctx, 0, sizeof(*ctx));
	gdi = LoadLibraryA("gdi32.dll");
	if (!gdi) {
		set_err(err, err_cap, "LoadLibraryA(gdi32.dll) failed");
		return false;
	}
	pEnum = (PFN_ENUMADAPTERS2)(void *)GetProcAddress(gdi, "D3DKMTEnumAdapters2");
	pClose = (PFN_CLOSEADAPTER)(void *)GetProcAddress(gdi, "D3DKMTCloseAdapter");
	pCreateDev = (PFN_CREATEDEVICE)(void *)GetProcAddress(gdi, "D3DKMTCreateDevice");
	pDestroy = (PFN_DESTROYDEVICE)(void *)GetProcAddress(gdi, "D3DKMTDestroyDevice");
	pEscape = (PFN_ESCAPE)(void *)GetProcAddress(gdi, "D3DKMTEscape");
	if (!pEnum || !pClose || !pCreateDev || !pDestroy || !pEscape) {
		FreeLibrary(gdi);
		set_err(err, err_cap, "D3DKMT entrypoints unavailable");
		return false;
	}
	ea.NumAdapters = KVK_WIN_MAX_ADAPTERS;
	ea.pAdapters = infos;
	if (pEnum(&ea) < 0 || !ea.NumAdapters) {
		FreeLibrary(gdi);
		set_err(err, err_cap, "D3DKMTEnumAdapters2 found no adapters");
		return false;
	}
	if (ea.NumAdapters > KVK_WIN_MAX_ADAPTERS)
		ea.NumAdapters = KVK_WIN_MAX_ADAPTERS;
	for (ULONG i = 0; i < ea.NumAdapters; i++) {
		struct ruxnwddm_escape_kosm_info ki;
		memset(&ki, 0, sizeof(ki));
		if (!chosen && kmt_escape_raw(pEscape, infos[i].hAdapter, 0,
					      RUXNWDDM_ESCAPE_KOSM_INFO, &ki, sizeof(ki), NULL) &&
		    ki.ready) {
			chosen = infos[i].hAdapter;
		} else {
			KMT_CLOSEADAPTER ca = { infos[i].hAdapter };
			pClose(&ca);
		}
	}
	if (!chosen) {
		FreeLibrary(gdi);
		set_err(err, err_cap, "no ready ruxnwddm Kosmodrom adapter");
		return false;
	}
	ctx->gdi32 = gdi;
	ctx->pfn_escape = (void *)pEscape;
	ctx->pfn_close_adapter = (void *)pClose;
	ctx->pfn_destroy_device = (void *)pDestroy;
	ctx->adapter = chosen;
	timeout_len = GetEnvironmentVariableA("RUXN_KOSM_TIMEOUT_MS", timeout_buf, sizeof(timeout_buf));
	ctx->timeout_ms = (timeout_len > 0 && timeout_len < sizeof(timeout_buf))
		? vk_split_parse_timeout_ms(timeout_buf)
		: KVK_WIN_TIMEOUT_DEFAULT_MS;

	KMT_CREATEDEVICE cd;
	memset(&cd, 0, sizeof(cd));
	cd.hAdapter = chosen;
	if (pCreateDev(&cd) < 0 || !cd.hDevice) {
		set_err(err, err_cap, "D3DKMTCreateDevice failed");
		vk_split_win_close(ctx);
		return false;
	}
	ctx->device = cd.hDevice;

	struct ruxnwddm_escape_kosm_open op;
	memset(&op, 0, sizeof(op));
	op.version = KOSM_VERSION;
	op.queues = 1u;
	op.ring_size = 256u << 10;
	op.values_count = 4096u;
	op.events_count = 4096u;
	op.compl_count = 1024u;
	if (!kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_OPEN, &op, sizeof(op), NULL) ||
	    !op.block_va || !op.device_va) {
		set_err(err, err_cap, "RUXNWDDM_ESCAPE_KOSM_OPEN failed");
		vk_split_win_close(ctx);
		return false;
	}
	ctx->ctx_index = op.ctx_index;
	ctx->version = op.version;
	ctx->hdr = (struct kosm_ctx_header *)(uintptr_t)op.block_va;
	ctx->dp = (const struct kosm_device_page *)(uintptr_t)op.device_va;
	ctx->doorbell = op.doorbell_va ? (volatile uint32_t *)(uintptr_t)op.doorbell_va : NULL;
	ctx->ring = (uint8_t *)ctx->hdr + ctx->hdr->ring_offset;
	ctx->ring_size = ctx->hdr->ring_size;
	ctx->values = (struct kosm_value_slot *)((uint8_t *)ctx->hdr + ctx->hdr->values_offset);
	ctx->values_count = ctx->hdr->values_count;
	if (ctx->hdr->regions_offset && ctx->hdr->regions_count) {
		ctx->regions = (const struct kosm_region_slot *)
			((const uint8_t *)ctx->hdr + ctx->hdr->regions_offset);
		ctx->regions_count = ctx->hdr->regions_count;
	}
	if (!ctx->hdr->ring_offset || (ctx->hdr->ring_offset & 7u) != 0u ||
	    !ctx->hdr->values_offset || (ctx->hdr->values_offset & 7u) != 0u ||
	    !ctx->hdr->regions_offset || (ctx->hdr->regions_offset & 7u) != 0u ||
	    !ctx->regions || ctx->regions_count < 2u ||
	    ctx->ring_size < 4096u || (ctx->ring_size & (ctx->ring_size - 1u)) != 0u ||
	    ctx->values_count < 2u) {
		set_err(err, err_cap, "invalid kosm context block layout");
		vk_split_win_close(ctx);
		return false;
	}
	ctx->ring_mask = ctx->ring_size - 1u;
	ctx->features = ctx->dp->caps.features;
	if (!(ctx->features & KOSM_FEATURE_VK_SPLIT)) {
		set_err(err, err_cap, "host does not advertise KOSM_FEATURE_VK_SPLIT");
		vk_split_win_close(ctx);
		return false;
	}

	struct ruxnwddm_escape_kosm_region rg;
	memset(&rg, 0, sizeof(rg));
	rg.size = KVK_WIN_REPLY_BYTES;
	rg.kind = KOSM_REGION_GUEST;
	if (!kmt_escape_ctx(ctx, RUXNWDDM_ESCAPE_KOSM_REGION, &rg, sizeof(rg), NULL) ||
	    !rg.region || !rg.user_va) {
		set_err(err, err_cap, "KOSM_REGION_GUEST reply allocation failed");
		vk_split_win_close(ctx);
		return false;
	}
	ctx->reply_region = rg.region;
	ctx->reply_serial = rg.serial;
	ctx->reply_size = KVK_WIN_REPLY_BYTES;
	ctx->reply_va = (uint8_t *)(uintptr_t)rg.user_va;
	if (!wait_region_ready(ctx, ctx->reply_region, ctx->reply_serial)) {
		set_err(err, err_cap, "KOSM_REGION_GUEST reply region failed host map");
		vk_split_win_close(ctx);
		return false;
	}

	struct vk_split_init init;
	uint32_t serial = ++ctx->next_serial;
	uint64_t reply_bytes = 0;
	uint32_t status = 0;
	if (!vk_split_encode_init(&init, 1u, serial, ctx->reply_region, 0u, ctx->reply_size) ||
	    !vk_split_win_ring_write(ctx, &init, sizeof(init)) ||
	    !vk_split_win_wait_value(ctx, 1u, serial, &reply_bytes, &status) ||
	    status != 0 || reply_bytes < sizeof(ctx->init_reply)) {
		set_err(err, err_cap, "KOSM_OP_VK_INIT handshake failed");
		vk_split_win_close(ctx);
		return false;
	}
	ctx->vk_split_active = true;
	memcpy(&ctx->init_reply, ctx->reply_va, sizeof(ctx->init_reply));
	ctx->init_reply.device_name[sizeof(ctx->init_reply.device_name) - 1] = '\0';
	return true;
}
