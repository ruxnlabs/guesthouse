// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Kosmodrom device layer for ruxnwddm: probes BAR 4, sets up the device page,
// kernel block, kernel ring, boot contiguous slab pool, MSI vector 2 DPC, and
// delayed reaper for closed contexts and regions.

#include "pvg_kosm.h"

#define POOL_TAG_KOSM	'ksxR'

static IO_WORKITEM_ROUTINE reap_work_cb;
static KDEFERRED_ROUTINE reap_timer_dpc;

static void sleep_us(ULONG us)
{
	LARGE_INTEGER interval;

	interval.QuadPart = -(LONGLONG)us * 10LL;
	KeDelayExecutionThread(KernelMode, FALSE, &interval);
}

static void queue_reap(RUXNWDDM_KOSM *kosm, BOOLEAN immediate)
{
	if (InterlockedCompareExchange(&kosm->stopping, 0, 0))
		return;
	if (immediate && kosm->reap_item) {
		if (InterlockedCompareExchange(&kosm->reap_busy, 1, 0) == 0) {
			KeClearEvent(&kosm->reap_idle);
			IoQueueWorkItem(kosm->reap_item, reap_work_cb, DelayedWorkQueue, kosm);
		}
		return;
	}
	{
		LARGE_INTEGER due;

		due.QuadPart = -(LONGLONG)KOSM_REAP_MS * 10000LL;
		KeSetTimer(&kosm->reap_timer, due, &kosm->reap_dpc);
	}
}

void kosm_count_add(RUXNWDDM_KOSM *kosm, ULONG64 *counter, LONG64 delta)
{
	KIRQL irql;

	KeAcquireSpinLock(&kosm->counts_lock, &irql);
	*counter = (ULONG64)((LONG64)*counter + delta);
	KeReleaseSpinLock(&kosm->counts_lock, irql);
}

BOOLEAN kosm_helper_gone(RUXNWDDM_KOSM *kosm)
{
	ULONG state, epoch;

	if (!kosm || !kosm->dev)
		return TRUE;
	if (InterlockedCompareExchange(&kosm->gone, 0, 0))
		return TRUE;
	state = *(volatile ULONG *)&kosm->dev->helper_state;
	epoch = *(volatile ULONG *)&kosm->dev->helper_epoch;
	if (state == KOSM_HELPER_GONE || epoch != kosm->helper_epoch) {
		InterlockedExchange(&kosm->gone, 1);
		return TRUE;
	}
	return FALSE;
}

void kosm_ring_doorbell(RUXNWDDM_KOSM *kosm)
{
	KeMemoryBarrier();
	if (*(volatile ULONG *)&kosm->dev->helper_sleeping && kosm->bar) {
		KOSM_MMIO_WRITE32(kosm->bar, 0, 1);
		kosm_count_add(kosm, &kosm->counts.doorbells, 1);
	}
}

NTSTATUS kosm_kring_put(RUXNWDDM_KOSM *kosm, const void *record, ULONG bytes)
{
	volatile struct kosm_kernel_block *kb = kosm->kb;
	ULONG64 start_ms, now_ms, head, tail, need;
	ULONG at;
	BOOLEAN waited = FALSE;

	if (!bytes || (bytes & 3u) || bytes > KOSM_KRING_SIZE / 2u)
		return STATUS_INVALID_PARAMETER;
	start_ms = KeQueryInterruptTime() / 10000ULL;

	ruxnwddm_lock(&kosm->kring_lock);
	head = kosm->kring_head;
	at = (ULONG)(head & (KOSM_KRING_SIZE - 1u));
	need = bytes + (at + bytes > KOSM_KRING_SIZE ? KOSM_KRING_SIZE - at : 0);

	for (;;) {
		if (kosm_helper_gone(kosm)) {
			ruxnwddm_unlock(&kosm->kring_lock);
			return STATUS_DEVICE_REMOVED;
		}
		tail = *(volatile ULONG64 *)&kb->kring_tail;
		KeMemoryBarrier();
		if (tail < kosm->kring_tail || tail > head) {
			InterlockedExchange(&kosm->gone, 1);
			ruxnwddm_record_ulong(L"KosmKringCorrupt", 1);
			continue;
		}
		kosm->kring_tail = tail;
		if (head - tail + need <= KOSM_KRING_SIZE)
			break;
		if (!waited) {
			kosm_count_add(kosm, &kosm->counts.kring_room_waits, 1);
			waited = TRUE;
		}
		kosm_ring_doorbell(kosm);
		now_ms = KeQueryInterruptTime() / 10000ULL;
		if (now_ms - start_ms >= KOSM_ROOM_WAIT_MS) {
			ruxnwddm_unlock(&kosm->kring_lock);
			return STATUS_DEVICE_BUSY;
		}
		sleep_us(100);
	}

	if (at + bytes > KOSM_KRING_SIZE) {
		*(ULONG *)(kosm->kring + at) = KOSM_HDR(KOSM_OP_PAD, 0, 0);
		head += KOSM_KRING_SIZE - at;
		at = 0;
	}
	RtlCopyMemory(kosm->kring + at, record, bytes);
	KeMemoryBarrier();
	head += bytes;
	kosm->kring_head = head;
	*(volatile ULONG64 *)&kb->kring_head = head;
	KeMemoryBarrier();
	kosm_count_add(kosm, &kosm->counts.kring_records, 1);
	ruxnwddm_unlock(&kosm->kring_lock);

	kosm_ring_doorbell(kosm);
	return STATUS_SUCCESS;
}

// ---------- Boot-time contiguous slab pool for KOSM_REGION_GUEST ----------

static ULONG pool_default_mib(void)
{
	PPHYSICAL_MEMORY_RANGE ranges = MmGetPhysicalMemoryRanges();
	ULONG64 total_bytes = 0;
	ULONG i, mib;

	if (!ranges)
		return KOSM_POOL_DEFAULT_MIB;
	for (i = 0; ranges[i].BaseAddress.QuadPart || ranges[i].NumberOfBytes.QuadPart; i++)
		total_bytes += (ULONG64)ranges[i].NumberOfBytes.QuadPart;
	ExFreePool(ranges);
	mib = (((ULONG)(total_bytes >> 20) / 8u) + 32u) & ~63u;
	if (mib < KOSM_POOL_DEFAULT_MIB)
		mib = KOSM_POOL_DEFAULT_MIB;
	if (mib > KOSM_POOL_MAX_MIB)
		mib = KOSM_POOL_MAX_MIB;
	return mib;
}

static void pool_init(RUXNWDDM_KOSM *kosm)
{
	ULONG want_mib = ruxnwddm_record_read_default(L"KosmPoolMiB", pool_default_mib());
	ULONG64 target, remaining;

	if (want_mib > KOSM_POOL_MAX_MIB)
		want_mib = KOSM_POOL_MAX_MIB;
	target = (ULONG64)want_mib << 20;
	remaining = target;

	while (remaining >= KOSM_SLAB_FALLBACK && kosm->slab_count < KOSM_MAX_SLABS) {
		SIZE_T try_bytes = remaining >= KOSM_SLAB_BYTES ? KOSM_SLAB_BYTES : KOSM_SLAB_FALLBACK;
		RUXNWDDM_KOSM_SLAB *s = &kosm->slabs[kosm->slab_count];
		NTSTATUS st = ruxnwddm_alloc_pages(&s->mem, try_bytes);

		if (!NT_SUCCESS(st) && try_bytes > KOSM_SLAB_FALLBACK) {
			try_bytes = KOSM_SLAB_FALLBACK;
			st = ruxnwddm_alloc_pages(&s->mem, try_bytes);
		}
		if (!NT_SUCCESS(st))
			break;
		s->pages = (ULONG)(try_bytes / KOSM_HOST_PAGE);
		s->free_pages = s->pages;
		RtlZeroMemory(s->bitmap, sizeof(s->bitmap));
		kosm->slab_count++;
		kosm->pool_bytes += try_bytes;
		remaining -= try_bytes;
	}
	ruxnwddm_record_ulong(L"KosmPoolMiBActual", (ULONG)(kosm->pool_bytes >> 20));
}

static BOOLEAN slab_bit(const RUXNWDDM_KOSM_SLAB *s, ULONG idx)
{
	return (s->bitmap[idx / 32u] & (1u << (idx % 32u))) != 0;
}

static void slab_mark(RUXNWDDM_KOSM_SLAB *s, ULONG first, ULONG count, BOOLEAN used)
{
	ULONG i;

	for (i = 0; i < count; i++) {
		ULONG idx = first + i;

		if (used)
			s->bitmap[idx / 32u] |= (1u << (idx % 32u));
		else
			s->bitmap[idx / 32u] &= ~(1u << (idx % 32u));
	}
	s->free_pages = used ? (s->free_pages - count) : (s->free_pages + count);
}

NTSTATUS kosm_pool_alloc(RUXNWDDM_KOSM *kosm, ULONG64 size, INT *slab_idx,
			 ULONG *first_page, ULONG *pages, RUXNWDDM_PAGES *direct,
			 PVOID *va_out, PHYSICAL_ADDRESS *phys_out)
{
	ULONG need = (ULONG)(size / KOSM_HOST_PAGE);
	ULONG i;

	*slab_idx = -1;
	*first_page = 0;
	*pages = 0;
	RtlZeroMemory(direct, sizeof(*direct));

	ruxnwddm_lock(&kosm->pool_lock);
	for (i = 0; i < kosm->slab_count; i++) {
		RUXNWDDM_KOSM_SLAB *s = &kosm->slabs[i];
		ULONG run = 0, p;

		if (s->free_pages < need)
			continue;
		for (p = 0; p < s->pages; p++) {
			run = slab_bit(s, p) ? 0 : (run + 1u);
			if (run == need) {
				ULONG start = p + 1u - need;
				SIZE_T off = (SIZE_T)start * KOSM_HOST_PAGE;

				slab_mark(s, start, need, TRUE);
				kosm->pool_used_bytes += size;
				*slab_idx = (INT)i;
				*first_page = start;
				*pages = need;
				*va_out = (PUCHAR)s->mem.va + off;
				phys_out->QuadPart = s->mem.phys.QuadPart + (LONGLONG)off;
				RtlZeroMemory(*va_out, (SIZE_T)size);
				ruxnwddm_unlock(&kosm->pool_lock);
				return STATUS_SUCCESS;
			}
		}
	}
	ruxnwddm_unlock(&kosm->pool_lock);

	if (!NT_SUCCESS(ruxnwddm_alloc_pages(direct, (SIZE_T)size)))
		return STATUS_INSUFFICIENT_RESOURCES;
	*va_out = direct->va;
	*phys_out = direct->phys;
	return STATUS_SUCCESS;
}

void kosm_pool_free(RUXNWDDM_KOSM *kosm, INT slab_idx, ULONG first_page,
		    ULONG pages, RUXNWDDM_PAGES *direct)
{
	if (slab_idx >= 0 && (ULONG)slab_idx < kosm->slab_count) {
		ruxnwddm_lock(&kosm->pool_lock);
		slab_mark(&kosm->slabs[slab_idx], first_page, pages, FALSE);
		kosm->pool_used_bytes -= (ULONG64)pages * KOSM_HOST_PAGE;
		ruxnwddm_unlock(&kosm->pool_lock);
		return;
	}
	ruxnwddm_free_pages(direct);
}

// ---------- Reaper and Vector 2 DPC ----------

static void reap_run(RUXNWDDM_KOSM *kosm)
{
	BOOLEAN gone = kosm_helper_gone(kosm);
	LIST_ENTRY done_regions, done_ctxs;
	PLIST_ENTRY link, next;
	BOOLEAN left;
	KIRQL irql;

	InitializeListHead(&done_regions);
	InitializeListHead(&done_ctxs);

	KeAcquireSpinLock(&kosm->reap_lock, &irql);
	for (link = kosm->reap_regions.Flink; link != &kosm->reap_regions; link = next) {
		RUXNWDDM_KOSM_REGION *r = CONTAINING_RECORD(link, RUXNWDDM_KOSM_REGION, reap_link);
		BOOLEAN let_go = gone ||
			*(volatile ULONG64 *)&r->ctx->kctx->free_done >= r->free_seq ||
			*(volatile ULONG *)&r->ctx->kctx->closed == r->ctx->open_serial;

		next = link->Flink;
		if (let_go) {
			RemoveEntryList(link);
			InsertTailList(&done_regions, link);
		}
	}
	for (link = kosm->reap_ctxs.Flink; link != &kosm->reap_ctxs; link = next) {
		RUXNWDDM_KOSM_CTX *c = CONTAINING_RECORD(link, RUXNWDDM_KOSM_CTX, reap_link);
		BOOLEAN let_go = gone ||
			*(volatile ULONG *)&c->kctx->closed == c->open_serial;

		next = link->Flink;
		if (let_go) {
			RemoveEntryList(link);
			InsertTailList(&done_ctxs, link);
		}
	}
	left = !IsListEmpty(&kosm->reap_regions) || !IsListEmpty(&kosm->reap_ctxs);
	KeReleaseSpinLock(&kosm->reap_lock, irql);

	while (!IsListEmpty(&done_regions)) {
		RUXNWDDM_KOSM_REGION *r;
		RUXNWDDM_KOSM_CTX *c;

		link = RemoveHeadList(&done_regions);
		r = CONTAINING_RECORD(link, RUXNWDDM_KOSM_REGION, reap_link);
		c = r->ctx;
		KeAcquireSpinLock(&c->wait_lock, &irql);
		c->reaping--;
		if (!c->closed)
			kosm_ctx_wait_bits_locked(c);
		KeReleaseSpinLock(&c->wait_lock, irql);
		kosm_region_drop(r);
	}
	while (!IsListEmpty(&done_ctxs)) {
		RUXNWDDM_KOSM_CTX *c;

		link = RemoveHeadList(&done_ctxs);
		c = CONTAINING_RECORD(link, RUXNWDDM_KOSM_CTX, reap_link);
		kosm_ctx_drop(c);
	}
	if (left)
		queue_reap(kosm, FALSE);
}

static void reap_work_cb(PDEVICE_OBJECT devobj, PVOID context)
{
	RUXNWDDM_KOSM *kosm = context;

	UNREFERENCED_PARAMETER(devobj);
	reap_run(kosm);
	InterlockedExchange(&kosm->reap_busy, 0);
	KeSetEvent(&kosm->reap_idle, IO_NO_INCREMENT, FALSE);
}

static void reap_timer_dpc(PKDPC dpc, PVOID context, PVOID arg1, PVOID arg2)
{
	RUXNWDDM_KOSM *kosm = context;

	UNREFERENCED_PARAMETER(dpc);
	UNREFERENCED_PARAMETER(arg1);
	UNREFERENCED_PARAMETER(arg2);
	queue_reap(kosm, TRUE);
}

void kosm_reap_add_region(RUXNWDDM_KOSM *kosm, RUXNWDDM_KOSM_REGION *region)
{
	KIRQL irql;

	KeAcquireSpinLock(&kosm->reap_lock, &irql);
	InsertTailList(&kosm->reap_regions, &region->reap_link);
	KeReleaseSpinLock(&kosm->reap_lock, irql);
	queue_reap(kosm, FALSE);
}

void kosm_reap_add_ctx(RUXNWDDM_KOSM *kosm, RUXNWDDM_KOSM_CTX *ctx)
{
	KIRQL irql;

	KeAcquireSpinLock(&kosm->reap_lock, &irql);
	InsertTailList(&kosm->reap_ctxs, &ctx->reap_link);
	KeReleaseSpinLock(&kosm->reap_lock, irql);
	queue_reap(kosm, FALSE);
}

void kosm_irq(RUXNWDDM_KOSM *kosm)
{
	if (kosm)
		InterlockedExchange(&kosm->irq_pending, 1);
}

void kosm_dpc(RUXNWDDM_KOSM *kosm)
{
	KIRQL irql;
	ULONG i, woken = 0;
	BOOLEAN gone, reap_nonempty;

	if (!kosm || !InterlockedExchange(&kosm->irq_pending, 0))
		return;

	gone = kosm_helper_gone(kosm);
	if (gone) {
		KeAcquireSpinLock(&kosm->ctx_lock, &irql);
		for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
			RUXNWDDM_KOSM_CTX *ctx = kosm->ctx[i];

			if (!ctx)
				continue;
			*(volatile ULONG *)&ctx->hdr->state = KOSM_STATE_HELPER_GONE;
			kosm_ctx_wake(ctx, TRUE);
			woken++;
		}
		KeReleaseSpinLock(&kosm->ctx_lock, irql);
		kosm_count_add(kosm, &kosm->counts.irqs, 1);
		kosm_count_add(kosm, &kosm->counts.woken, woken);
		queue_reap(kosm, TRUE);
		return;
	}

	KeAcquireSpinLock(&kosm->reap_lock, &irql);
	reap_nonempty = !IsListEmpty(&kosm->reap_regions) || !IsListEmpty(&kosm->reap_ctxs);
	KeReleaseSpinLock(&kosm->reap_lock, irql);
	if (reap_nonempty)
		queue_reap(kosm, TRUE);

	KeAcquireSpinLock(&kosm->ctx_lock, &irql);
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		RUXNWDDM_KOSM_CTX *ctx = kosm->ctx[i];
		ULONG wait_bits;

		if (!ctx)
			continue;
		wait_bits = *(volatile ULONG *)&kosm->kb->ctx_wait[i];
		if (!(wait_bits & ~KOSM_WAIT_CLOSE))
			continue;
		kosm_ctx_wake(ctx, FALSE);
		woken++;
	}
	KeReleaseSpinLock(&kosm->ctx_lock, irql);

	kosm_count_add(kosm, &kosm->counts.irqs, 1);
	kosm_count_add(kosm, &kosm->counts.woken, woken);
}

// ---------- Probe & teardown ----------

static void free_blocks(RUXNWDDM_KOSM *kosm)
{
	ruxnwddm_free_pages(&kosm->kb_pages);
	ruxnwddm_free_pages(&kosm->dev_pages);
}

NTSTATUS kosm_start(RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_KOSM *kosm;
	ULONG enable, status, waited = 0;

	a->kosm = NULL;
	enable = ruxnwddm_record_read_default(L"KosmEnable", 1);
	if (!enable || !a->kosm_phys.QuadPart || a->kosm_length < KOSM_BAR_BYTES ||
	    !a->interrupt_messages) {
		ruxnwddm_record_ulong(L"KosmReady", 0);
		return STATUS_SUCCESS;
	}

	kosm = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*kosm), POOL_TAG_KOSM);
	if (!kosm)
		return STATUS_INSUFFICIENT_RESOURCES;
	kosm->adapter = a;
	kosm->doorbell_phys = a->kosm_phys;
	kosm->bar = MmMapIoSpaceEx(a->kosm_phys, KOSM_BAR_BYTES, PAGE_READWRITE | PAGE_NOCACHE);
	if (!kosm->bar) {
		ExFreePoolWithTag(kosm, POOL_TAG_KOSM);
		return STATUS_INSUFFICIENT_RESOURCES;
	}

	if (KOSM_MMIO_READ32(kosm->bar, KOSM_REG_ID) != KOSM_ID_VALUE)
		goto no_kosm;
	status = KOSM_MMIO_READ32(kosm->bar, KOSM_REG_STATUS);
	if (!(status & KOSM_STATUS_READY) || (status & KOSM_STATUS_GONE)) {
		ruxnwddm_record_ulong(L"KosmStatus", status);
		goto no_kosm;
	}

	if (!NT_SUCCESS(ruxnwddm_alloc_pages(&kosm->dev_pages, KOSM_HOST_PAGE)) ||
	    !NT_SUCCESS(ruxnwddm_alloc_pages(&kosm->kb_pages, KOSM_KBLOCK_BYTES))) {
		free_blocks(kosm);
		goto no_kosm;
	}
	kosm->dev = kosm->dev_pages.va;
	kosm->kb = kosm->kb_pages.va;
	kosm->kring = (UCHAR *)kosm->kb + KOSM_KRING_OFFSET;
	kosm->kb->magic = KOSM_MAGIC;
	kosm->kb->version = KOSM_VERSION;
	kosm->kb->kring_offset = KOSM_KRING_OFFSET;
	kosm->kb->kring_size = KOSM_KRING_SIZE;

	KeInitializeSpinLock(&kosm->ctx_lock);
	KeInitializeSpinLock(&kosm->reap_lock);
	KeInitializeSpinLock(&kosm->counts_lock);
	ruxnwddm_lock_init(&kosm->lock);
	ruxnwddm_lock_init(&kosm->kring_lock);
	ruxnwddm_lock_init(&kosm->pool_lock);
	InitializeListHead(&kosm->reap_regions);
	InitializeListHead(&kosm->reap_ctxs);
	KeInitializeEvent(&kosm->reap_idle, NotificationEvent, TRUE);
	KeInitializeTimer(&kosm->reap_timer);
	KeInitializeDpc(&kosm->reap_dpc, reap_timer_dpc, kosm);
	kosm->reap_item = IoAllocateWorkItem(a->pdo);
	if (!kosm->reap_item) {
		free_blocks(kosm);
		goto no_kosm;
	}

	KeMemoryBarrier();
	KOSM_MMIO_WRITE64(kosm->bar, KOSM_REG_KBLOCK, (ULONG64)kosm->kb_pages.phys.QuadPart);
	KOSM_MMIO_WRITE64(kosm->bar, KOSM_REG_KBLOCK_SIZE, KOSM_KBLOCK_BYTES);
	KOSM_MMIO_WRITE64(kosm->bar, KOSM_REG_DEVPAGE, (ULONG64)kosm->dev_pages.phys.QuadPart);
	KOSM_MMIO_WRITE32(kosm->bar, KOSM_REG_SETUP, 1);

	while (*(volatile ULONG *)&kosm->dev->magic != KOSM_MAGIC) {
		if (waited >= KOSM_MAGIC_WAIT_MS) {
			IoFreeWorkItem(kosm->reap_item);
			kosm->reap_item = NULL;
			ruxnwddm_record_ulong(L"KosmReady", 0);
			goto keep_pages_out;
		}
		sleep_us(500);
		waited++;
	}
	KeMemoryBarrier();
	kosm->helper_version = *(volatile ULONG *)&kosm->dev->version;
	kosm->helper_epoch = *(volatile ULONG *)&kosm->dev->helper_epoch;
	if ((kosm->helper_version >> 16) != KOSM_VERSION_MAJOR) {
		IoFreeWorkItem(kosm->reap_item);
		kosm->reap_item = NULL;
		ruxnwddm_record_ulong(L"KosmHelperVersion", kosm->helper_version);
		ruxnwddm_record_ulong(L"KosmReady", 0);
		goto keep_pages_out;
	}

	kosm->pages_enabled = ((kosm->helper_version & 0xffffu) >= 5u &&
			       ruxnwddm_record_read_default(L"KosmPagesEnable", 1) != 0);
	if (!kosm->pages_enabled || ruxnwddm_record_read(L"KosmPoolMiB") != 0)
		pool_init(kosm);
	else
		ruxnwddm_record_ulong(L"KosmPoolMiBActual", 0);
	a->kosm = kosm;
	ruxnwddm_record_ulong(L"KosmReady", 1);
	ruxnwddm_record_ulong(L"KosmHelperVersion", kosm->helper_version);
	ruxnwddm_record_ulong(L"KosmPagesEnabled", kosm->pages_enabled ? 1 : 0);
	return STATUS_SUCCESS;

no_kosm:
	MmUnmapIoSpace((PVOID)kosm->bar, KOSM_BAR_BYTES);
	ExFreePoolWithTag(kosm, POOL_TAG_KOSM);
	ruxnwddm_record_ulong(L"KosmReady", 0);
	return STATUS_SUCCESS;

keep_pages_out:
	// The helper was handed dev_pages and kb_pages addresses; keep them allocated.
	MmUnmapIoSpace((PVOID)kosm->bar, KOSM_BAR_BYTES);
	kosm->bar = NULL;
	return STATUS_SUCCESS;
}

void kosm_stop(RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_KOSM *kosm = a->kosm;
	ULONG i;
	KIRQL irql;

	if (!kosm)
		return;
	a->kosm = NULL;
	InterlockedExchange(&kosm->stopping, 1);
	KeCancelTimer(&kosm->reap_timer);
	KeFlushQueuedDpcs();
	InterlockedExchange(&kosm->gone, 1);

	KeAcquireSpinLock(&kosm->ctx_lock, &irql);
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		if (kosm->ctx[i])
			kosm_ctx_wake(kosm->ctx[i], TRUE);
	}
	KeReleaseSpinLock(&kosm->ctx_lock, irql);

	KeWaitForSingleObject(&kosm->reap_idle, Executive, KernelMode, FALSE, NULL);
	reap_run(kosm);
	if (kosm->reap_item) {
		IoFreeWorkItem(kosm->reap_item);
		kosm->reap_item = NULL;
	}
	if (kosm->bar) {
		MmUnmapIoSpace((PVOID)kosm->bar, KOSM_BAR_BYTES);
		kosm->bar = NULL;
	}
	for (i = 0; i < kosm->slab_count; i++) {
		if (kosm->slabs[i].free_pages == kosm->slabs[i].pages)
			ruxnwddm_free_pages(&kosm->slabs[i].mem);
	}
}
