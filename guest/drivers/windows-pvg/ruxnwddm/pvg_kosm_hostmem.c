// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Kosmodrom: host-memory PCI BAR 2 window (KOSM_FEATURE_HOSTMEM_BAR).
//
// Regions of 2 MiB and above are backed by 2 MiB chunks carved from PCI BAR 2
// (mapped Normal WB Cacheable via MmMapIoSpaceEx(PAGE_READWRITE) for kernel
// zeroing and MmCached for user-mode MDLs), avoiding guest RAM pressure.
// Fresh chunks stay untouched so host RAM is not faulted until written; reused
// chunks are zeroed outside the spinlock before returning to userspace. On
// retirement, BAR 4 page 1 DISCARD_OFF/DISCARD_LEN release host pages before
// the chunks return to the free bitmap.

#include "pvg_kosm.h"

#define POOL_TAG_HMEM	'mhxR'

BOOLEAN kosm_hostmem_enabled(const RUXNWDDM_KOSM *kosm)
{
	return kosm && kosm->hostmem_on;
}

void kosm_hostmem_init(RUXNWDDM_KOSM *kosm)
{
	RUXNWDDM_ADAPTER *a = kosm->adapter;
	ULONG64 reg_size, chunks64;
	ULONG chunks, words, features;
	SIZE_T bitmap_bytes;

	KeInitializeSpinLock(&kosm->hostmem_lock);
	ruxnwddm_lock_init(&kosm->discard_lock);
	kosm->hostmem_on = FALSE;

	if (!ruxnwddm_record_read_default(L"KosmHostmemEnable", 1))
		goto record_off;
	if (!a->hostmem_phys.QuadPart || a->hostmem_length < KOSM_HOSTMEM_CHUNK)
		goto record_off;
	features = *(volatile ULONG *)&kosm->dev->caps.features;
	if (!(features & KOSM_FEATURE_HOSTMEM_BAR))
		goto record_off;

	reg_size = KOSM_MMIO_READ64(kosm->bar, KOSM_REG_HOSTMEM_SIZE);
	if (reg_size < KOSM_HOSTMEM_CHUNK || reg_size > a->hostmem_length ||
	    (reg_size & (KOSM_HOSTMEM_CHUNK - 1ULL)) != 0)
		goto record_off;

	chunks64 = reg_size >> KOSM_HOSTMEM_SHIFT;
	if (!chunks64 || chunks64 > MAXULONG / 2u)
		goto record_off;
	chunks = (ULONG)chunks64;
	words = (chunks + 31u) / 32u;
	bitmap_bytes = (SIZE_T)words * sizeof(ULONG);

	// Map Normal WB Cacheable (PAGE_READWRITE, never PAGE_NOCACHE / WC).
	kosm->hostmem_va = MmMapIoSpaceEx(a->hostmem_phys, (SIZE_T)reg_size, PAGE_READWRITE);
	if (!kosm->hostmem_va)
		goto record_off;

	kosm->hostmem_used_buf = ExAllocatePool2(POOL_FLAG_NON_PAGED, bitmap_bytes, POOL_TAG_HMEM);
	kosm->hostmem_dirty_buf = ExAllocatePool2(POOL_FLAG_NON_PAGED, bitmap_bytes, POOL_TAG_HMEM);
	if (!kosm->hostmem_used_buf || !kosm->hostmem_dirty_buf) {
		if (kosm->hostmem_used_buf) {
			ExFreePoolWithTag(kosm->hostmem_used_buf, POOL_TAG_HMEM);
			kosm->hostmem_used_buf = NULL;
		}
		if (kosm->hostmem_dirty_buf) {
			ExFreePoolWithTag(kosm->hostmem_dirty_buf, POOL_TAG_HMEM);
			kosm->hostmem_dirty_buf = NULL;
		}
		MmUnmapIoSpace(kosm->hostmem_va, (SIZE_T)reg_size);
		kosm->hostmem_va = NULL;
		goto record_off;
	}

	RtlInitializeBitMap(&kosm->hostmem_used, kosm->hostmem_used_buf, chunks);
	RtlInitializeBitMap(&kosm->hostmem_dirty, kosm->hostmem_dirty_buf, chunks);
	RtlClearAllBits(&kosm->hostmem_used);
	RtlClearAllBits(&kosm->hostmem_dirty);

	kosm->hostmem_phys = a->hostmem_phys;
	kosm->hostmem_size = reg_size;
	kosm->hostmem_total_chunks = chunks;
	kosm->hostmem_on = TRUE;
	ruxnwddm_record_ulong(L"KosmHostmemMiB", (ULONG)(reg_size >> 20));
	ruxnwddm_record_ulong(L"KosmHostmemActive", 1);
	return;

record_off:
	ruxnwddm_record_ulong(L"KosmHostmemMiB", 0);
	ruxnwddm_record_ulong(L"KosmHostmemActive", 0);
}

void kosm_hostmem_stop(RUXNWDDM_KOSM *kosm)
{
	KIRQL irql;
	PVOID va;
	ULONG64 size;
	ULONG *used_buf, *dirty_buf;

	if (!kosm)
		return;
	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	kosm->hostmem_on = FALSE;
	va = kosm->hostmem_va;
	size = kosm->hostmem_size;
	used_buf = kosm->hostmem_used_buf;
	dirty_buf = kosm->hostmem_dirty_buf;
	kosm->hostmem_va = NULL;
	kosm->hostmem_used_buf = NULL;
	kosm->hostmem_dirty_buf = NULL;
	kosm->hostmem_size = 0;
	kosm->hostmem_total_chunks = 0;
	KeReleaseSpinLock(&kosm->hostmem_lock, irql);

	if (va && size)
		MmUnmapIoSpace(va, (SIZE_T)size);
	if (used_buf)
		ExFreePoolWithTag(used_buf, POOL_TAG_HMEM);
	if (dirty_buf)
		ExFreePoolWithTag(dirty_buf, POOL_TAG_HMEM);
}

NTSTATUS kosm_hostmem_alloc(RUXNWDDM_KOSM *kosm, ULONG64 size,
			    ULONG *chunk_out, ULONG *chunks_out)
{
	ULONG chunks = (ULONG)((size + KOSM_HOSTMEM_CHUNK - 1ULL) >> KOSM_HOSTMEM_SHIFT);
	ULONG start, i;
	KIRQL irql;

	if (!chunks)
		return STATUS_INSUFFICIENT_RESOURCES;

	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	if (!kosm->hostmem_on || !kosm->hostmem_used_buf || chunks > kosm->hostmem_total_chunks) {
		KeReleaseSpinLock(&kosm->hostmem_lock, irql);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	start = RtlFindClearBitsAndSet(&kosm->hostmem_used, chunks, 0);
	KeReleaseSpinLock(&kosm->hostmem_lock, irql);
	if (start == MAXULONG)
		return STATUS_INSUFFICIENT_RESOURCES;

	// Zero only chunks previously handed out. Fresh chunks stay untouched
	// so host RAM is not faulted until the guest writes them.
	for (i = 0; i < chunks; i++) {
		ULONG idx = start + i;
		BOOLEAN was_dirty = FALSE;
		PVOID va;

		KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
		va = kosm->hostmem_va;
		if (kosm->hostmem_dirty_buf && idx < kosm->hostmem_total_chunks) {
			was_dirty = RtlCheckBit(&kosm->hostmem_dirty, idx) != 0;
			if (!was_dirty)
				RtlSetBit(&kosm->hostmem_dirty, idx);
		}
		KeReleaseSpinLock(&kosm->hostmem_lock, irql);
		if (was_dirty && va)
			RtlZeroMemory((PUCHAR)va + ((SIZE_T)idx << KOSM_HOSTMEM_SHIFT),
				      (SIZE_T)KOSM_HOSTMEM_CHUNK);
	}

	kosm_count_add(kosm, &kosm->counts.hostmem_chunks, chunks);
	kosm_count_add(kosm, &kosm->counts.hostmem_bytes,
		       (LONG64)((ULONG64)chunks << KOSM_HOSTMEM_SHIFT));
	*chunk_out = start;
	*chunks_out = chunks;
	return STATUS_SUCCESS;
}

NTSTATUS kosm_hostmem_map_user(const RUXNWDDM_KOSM *kosm, ULONG chunk, SIZE_T bytes,
			       PMDL *mdl_out, PVOID *user_out)
{
	PHYSICAL_ADDRESS phys;
	PMDL mdl;
	PPFN_NUMBER pfns;
	SIZE_T count = bytes >> PAGE_SHIFT, i;
	PFN_NUMBER base_pfn;
	PVOID user = NULL;

	*mdl_out = NULL;
	*user_out = NULL;
	if (!kosm || !kosm->hostmem_on || !bytes || (bytes & (PAGE_SIZE - 1)))
		return STATUS_INVALID_PARAMETER;
	phys.QuadPart = kosm->hostmem_phys.QuadPart +
			(LONGLONG)((ULONG64)chunk << KOSM_HOSTMEM_SHIFT);
	base_pfn = (PFN_NUMBER)(phys.QuadPart >> PAGE_SHIFT);

	mdl = IoAllocateMdl(NULL, (ULONG)bytes, FALSE, FALSE, NULL);
	if (!mdl)
		return STATUS_INSUFFICIENT_RESOURCES;
	mdl->MdlFlags |= MDL_PAGES_LOCKED | MDL_IO_SPACE;
	pfns = MmGetMdlPfnArray(mdl);
	for (i = 0; i < count; i++)
		pfns[i] = base_pfn + i;

	// Map Normal WB Cacheable (MmCached), matching Stage-2 Normal WB RAM.
	__try {
		user = MmMapLockedPagesSpecifyCache(mdl, UserMode, MmCached, NULL, FALSE,
						    NormalPagePriority | MdlMappingNoExecute);
	} __except (EXCEPTION_EXECUTE_HANDLER) {
		user = NULL;
	}
	if (!user) {
		IoFreeMdl(mdl);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	*mdl_out = mdl;
	*user_out = user;
	return STATUS_SUCCESS;
}

static void hostmem_discard(RUXNWDDM_KOSM *kosm, ULONG chunk, ULONG chunks)
{
	ULONG64 off = (ULONG64)chunk << KOSM_HOSTMEM_SHIFT;
	ULONG64 rem = (ULONG64)chunks << KOSM_HOSTMEM_SHIFT;

	if (!kosm->bar || InterlockedCompareExchange(&kosm->stopping, 0, 0))
		return;
	while (rem) {
		ULONG64 step = rem > KOSM_HOSTMEM_DISCARD_MAX ? KOSM_HOSTMEM_DISCARD_MAX : rem;

		ruxnwddm_lock(&kosm->discard_lock);
		if (kosm->bar) {
			KOSM_MMIO_WRITE64(kosm->bar, KOSM_REG_DISCARD_OFF, off);
			KOSM_MMIO_WRITE64(kosm->bar, KOSM_REG_DISCARD_LEN, step);
		}
		ruxnwddm_unlock(&kosm->discard_lock);
		off += step;
		rem -= step;
	}
}

void kosm_hostmem_free(RUXNWDDM_KOSM *kosm, ULONG chunk, ULONG chunks, BOOLEAN discard)
{
	KIRQL irql;
	BOOLEAN freed = FALSE;

	if (!kosm || !chunks)
		return;
	if (discard)
		hostmem_discard(kosm, chunk, chunks);
	// Keep hostmem_dirty bits set so the next reuse zeroes for isolation.
	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	if (kosm->hostmem_used_buf && chunk + chunks <= kosm->hostmem_total_chunks) {
		RtlClearBits(&kosm->hostmem_used, chunk, chunks);
		freed = TRUE;
	}
	KeReleaseSpinLock(&kosm->hostmem_lock, irql);
	if (freed) {
		kosm_count_add(kosm, &kosm->counts.hostmem_chunks, -(LONG64)chunks);
		kosm_count_add(kosm, &kosm->counts.hostmem_bytes,
			       -(LONG64)((ULONG64)chunks << KOSM_HOSTMEM_SHIFT));
	}
}
