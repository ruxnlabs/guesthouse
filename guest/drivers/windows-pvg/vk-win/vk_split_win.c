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

static bool kmt_escape(HMODULE gdi, D3DKMT_HANDLE adapter, D3DKMT_HANDLE device,
		       unsigned int cmd, void *buf, unsigned int bytes, NTSTATUS *st_out)
{
	PFN_ESCAPE pEscape = (PFN_ESCAPE)(void *)GetProcAddress(gdi, "D3DKMTEscape");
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

void vk_split_win_publish(struct vk_split_win_ctx *ctx)
{
	if (!ctx || !ctx->hdr)
		return;
	__atomic_store_n(&ctx->hdr->ring_head, ctx->ring_head, __ATOMIC_RELEASE);
	__atomic_thread_fence(__ATOMIC_SEQ_CST);
	if (ctx->dp && __atomic_load_n(&ctx->dp->helper_sleeping, __ATOMIC_RELAXED) != 0) {
		if (ctx->doorbell) {
			*ctx->doorbell = 1u;
		} else {
			struct ruxnwddm_escape_kosm_doorbell db;
			memset(&db, 0, sizeof(db));
			kmt_escape((HMODULE)ctx->gdi32, ctx->adapter, ctx->device,
				   RUXNWDDM_ESCAPE_KOSM_DOORBELL, &db, sizeof(db), NULL);
		}
	}
}

static bool vk_split_win_wait_room(struct vk_split_win_ctx *ctx, uint64_t need)
{
	uint64_t target;
	ULONGLONG deadline;

	if (!ctx || !ctx->hdr || need > (uint64_t)ctx->ring_size)
		return false;
	target = vk_split_ring_wait_target(ctx->ring_head, ctx->ring_size, need);
	for (unsigned i = 0; i < 200u; i++) {
		ctx->cached_tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
		if (vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need))
			return true;
		if (__atomic_load_n(&ctx->hdr->state, __ATOMIC_ACQUIRE) != KOSM_STATE_OK)
			return false;
		YieldProcessor();
	}
	vk_split_win_publish(ctx);
	deadline = GetTickCount64() + 5000ULL;
	while (GetTickCount64() < deadline) {
		struct ruxnwddm_escape_kosm_wait w;
		NTSTATUS st = 0;

		if (__atomic_load_n(&ctx->hdr->state, __ATOMIC_ACQUIRE) != KOSM_STATE_OK)
			return false;
		ctx->cached_tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
		if (vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need))
			return true;
		memset(&w, 0, sizeof(w));
		w.what = KOSM_WAIT_CONSUMED;
		w.value = target;
		w.timeout_ns = 100000000LL;
		if (!kmt_escape((HMODULE)ctx->gdi32, ctx->adapter, ctx->device,
				RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st) &&
		    st != 0x00000102L /* STATUS_TIMEOUT */)
			return false;
	}
	ctx->cached_tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
	return vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need);
}

bool vk_split_win_ring_write(struct vk_split_win_ctx *ctx, const void *rec, uint32_t bytes)
{
	uint32_t pad = 0, need, idx;

	if (!ctx || !ctx->hdr || !bytes || (bytes & 3u) != 0u || bytes > ctx->ring_size / 2u)
		return false;
	if (__atomic_load_n(&ctx->hdr->state, __ATOMIC_ACQUIRE) != KOSM_STATE_OK)
		return false;
	need = vk_split_ring_need(ctx->ring_head, ctx->ring_size, bytes, &pad);
	if (!vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need)) {
		ctx->cached_tail = __atomic_load_n(&ctx->hdr->ring_tail, __ATOMIC_ACQUIRE);
		if (!vk_split_ring_has_room(ctx->ring_head, ctx->cached_tail, ctx->ring_size, need) &&
		    !vk_split_win_wait_room(ctx, need))
			return false;
	}
	if (pad) {
		idx = (uint32_t)(ctx->ring_head & ctx->ring_mask);
		*(uint32_t *)(ctx->ring + idx) = KOSM_HDR(KOSM_OP_PAD, 0u, 0u);
		if (pad > 4u)
			memset(ctx->ring + idx + 4u, 0, pad - 4u);
		ctx->ring_head += pad;
	}
	memcpy(ctx->ring + (ctx->ring_head & ctx->ring_mask), rec, bytes);
	ctx->ring_head += bytes;
	return true;
}

bool vk_split_win_wait_value(struct vk_split_win_ctx *ctx, uint32_t slot, uint32_t serial,
			     uint64_t *val_out, uint32_t *status_out)
{
	const struct kosm_value_slot *vs;
	ULONGLONG deadline;

	if (!ctx || !ctx->hdr || slot >= ctx->values_count)
		return false;
	vs = &ctx->values[slot];
	vk_split_win_publish(ctx);
	deadline = GetTickCount64() + 5000ULL;
	while (GetTickCount64() < deadline) {
		struct ruxnwddm_escape_kosm_wait w;
		NTSTATUS st = 0;

		if (__atomic_load_n(&vs->serial, __ATOMIC_ACQUIRE) == serial) {
			if (val_out)
				*val_out = vs->value;
			if (status_out)
				*status_out = vs->status;
			return true;
		}
		if (__atomic_load_n(&ctx->hdr->state, __ATOMIC_ACQUIRE) != KOSM_STATE_OK)
			return false;
		memset(&w, 0, sizeof(w));
		w.what = KOSM_WAIT_VALUE;
		w.value = __atomic_load_n(&ctx->hdr->values_seq, __ATOMIC_ACQUIRE);
		w.timeout_ns = 100000000LL;
		kmt_escape((HMODULE)ctx->gdi32, ctx->adapter, ctx->device,
			   RUXNWDDM_ESCAPE_KOSM_WAIT, &w, sizeof(w), &st);
	}
	return false;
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
			kmt_escape(gdi, ctx->adapter, ctx->device,
				   RUXNWDDM_ESCAPE_KOSM_REGION_FREE, &rf, sizeof(rf), NULL);
		}
		if (ctx->hdr) {
			struct ruxnwddm_escape_kosm_close cl;
			memset(&cl, 0, sizeof(cl));
			kmt_escape(gdi, ctx->adapter, ctx->device,
				   RUXNWDDM_ESCAPE_KOSM_CLOSE, &cl, sizeof(cl), NULL);
		}
		{
			PFN_DESTROYDEVICE pDestroy = (PFN_DESTROYDEVICE)(void *)
				GetProcAddress(gdi, "D3DKMTDestroyDevice");
			if (pDestroy) {
				KMT_DESTROYDEVICE dd = { ctx->device };
				pDestroy(&dd);
			}
		}
	}
	if (gdi && ctx->adapter) {
		PFN_CLOSEADAPTER pClose = (PFN_CLOSEADAPTER)(void *)
			GetProcAddress(gdi, "D3DKMTCloseAdapter");
		if (pClose) {
			KMT_CLOSEADAPTER ca = { ctx->adapter };
			pClose(&ca);
		}
	}
	memset(ctx, 0, sizeof(*ctx));
}

bool vk_split_win_open(struct vk_split_win_ctx *ctx, char *err, size_t err_cap)
{
	HMODULE gdi;
	PFN_ENUMADAPTERS2 pEnum;
	PFN_CLOSEADAPTER pClose;
	PFN_CREATEDEVICE pCreateDev;
	KMT_ADAPTERINFO infos[KVK_WIN_MAX_ADAPTERS];
	KMT_ENUMADAPTERS2 ea;
	D3DKMT_HANDLE chosen = 0;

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
	if (!pEnum || !pClose || !pCreateDev) {
		set_err(err, err_cap, "D3DKMT entrypoints unavailable");
		return false;
	}
	ea.NumAdapters = KVK_WIN_MAX_ADAPTERS;
	ea.pAdapters = infos;
	if (pEnum(&ea) < 0 || !ea.NumAdapters) {
		set_err(err, err_cap, "D3DKMTEnumAdapters2 found no adapters");
		return false;
	}
	for (ULONG i = 0; i < ea.NumAdapters; i++) {
		struct ruxnwddm_escape_kosm_info ki;
		memset(&ki, 0, sizeof(ki));
		if (!chosen && kmt_escape(gdi, infos[i].hAdapter, 0,
					  RUXNWDDM_ESCAPE_KOSM_INFO, &ki, sizeof(ki), NULL) &&
		    ki.ready) {
			chosen = infos[i].hAdapter;
		} else {
			KMT_CLOSEADAPTER ca = { infos[i].hAdapter };
			pClose(&ca);
		}
	}
	if (!chosen) {
		set_err(err, err_cap, "no ready ruxnwddm Kosmodrom adapter");
		return false;
	}
	ctx->gdi32 = gdi;
	ctx->adapter = chosen;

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
	if (!kmt_escape(gdi, ctx->adapter, ctx->device,
			RUXNWDDM_ESCAPE_KOSM_OPEN, &op, sizeof(op), NULL) ||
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
	ctx->ring_mask = ctx->ring_size - 1u;
	ctx->values = (struct kosm_value_slot *)((uint8_t *)ctx->hdr + ctx->hdr->values_offset);
	ctx->values_count = ctx->hdr->values_count;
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
	if (!kmt_escape(gdi, ctx->adapter, ctx->device,
			RUXNWDDM_ESCAPE_KOSM_REGION, &rg, sizeof(rg), NULL) ||
	    !rg.region || !rg.user_va) {
		set_err(err, err_cap, "KOSM_REGION_GUEST reply allocation failed");
		vk_split_win_close(ctx);
		return false;
	}
	ctx->reply_region = rg.region;
	ctx->reply_serial = rg.serial;
	ctx->reply_size = KVK_WIN_REPLY_BYTES;
	ctx->reply_va = (uint8_t *)(uintptr_t)rg.user_va;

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
	memcpy(&ctx->init_reply, ctx->reply_va, sizeof(ctx->init_reply));
	ctx->init_reply.device_name[sizeof(ctx->init_reply.device_name) - 1] = '\0';
	return true;
}
