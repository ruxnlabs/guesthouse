// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Kosmodrom: host-memory PCI BAR 2 window (KOSM_FEATURE_HOSTMEM_BAR).
//
// Regions of 2 MiB and above are backed by 2 MiB chunks carved from PCI BAR 2
// (mapped Normal WB Cacheable via MmMapIoSpaceEx(PAGE_READWRITE) for kernel
// zeroing and MmCached for user-mode MDLs), avoiding guest RAM pressure.
// Fresh chunks stay untouched so host RAM is not faulted until written; dirty
// chunks reused by the same live owner_id skip zeroing while cross-owner reuse
// zeroes strictly outside the spinlock before returning to userspace. On
// retirement, BAR 4 page 1 DISCARD_OFF/DISCARD_LEN release host pages before
// the chunks return to the free bitmap. Discard (MADV_FREE_REUSABLE) does not
// guarantee zeroed pages on reuse, so hostmem_dirty and hostmem_owner persist.
// On stop/unload, kosm_hostmem_stop() zeroes and discards every freed dirty
// chunk without touching chunks still marked in use (live userspace mappings
// or in-flight helper regions); any retained or still-used chunks record a
// per-boot volatile flag so subsequent starts/reloads on the same VM boot
// lazily zero each chunk on first allocation without faulting untouched RAM.

#include "pvg_kosm.h"

#define POOL_TAG_HMEM			'mhxR'
// Sentinel stored in hostmem_owner[idx] while hostmem_used[idx] is set to mark
// a foreign-dirty chunk that must be zeroed outside hostmem_lock.
#define KOSM_HOSTMEM_OWNER_NEED_ZERO	MAXULONG64

// Module-level fallback paired with Parameters\Runtime\HostmemRetained so
// retained BAR 2 state survives both RemoveDevice -> AddDevice and full
// driver unload/reload within the same VM boot.
static volatile LONG g_hostmem_retained_on_stop;

BOOLEAN kosm_hostmem_enabled(const RUXNWDDM_KOSM *kosm)
{
	return kosm && kosm->hostmem_on;
}

void kosm_hostmem_init(RUXNWDDM_KOSM *kosm)
{
	RUXNWDDM_ADAPTER *a = kosm->adapter;
	ULONG64 reg_size, chunks64;
	ULONG chunks, words, features;
	SIZE_T bitmap_bytes, owner_bytes;

	KeInitializeSpinLock(&kosm->hostmem_lock);
	ruxnwddm_lock_init(&kosm->discard_lock);
	KeInitializeEvent(&kosm->hostmem_idle, NotificationEvent, TRUE);
	kosm->hostmem_idle_init = TRUE;
	kosm->hostmem_zeroing = 0;
	kosm->hostmem_on = FALSE;
	kosm->hostmem_unclean_start = FALSE;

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
	if (!chunks64 || chunks64 > MAXULONG / sizeof(ULONG64))
		goto record_off;
	chunks = (ULONG)chunks64;
	words = (chunks + 31u) / 32u;
	bitmap_bytes = (SIZE_T)words * sizeof(ULONG);
	owner_bytes = (SIZE_T)chunks * sizeof(ULONG64);

	// Map Normal WB Cacheable (PAGE_READWRITE, never PAGE_NOCACHE / WC).
	kosm->hostmem_va = MmMapIoSpaceEx(a->hostmem_phys, (SIZE_T)reg_size, PAGE_READWRITE);
	if (!kosm->hostmem_va)
		goto record_off;

	kosm->hostmem_used_buf = ExAllocatePool2(POOL_FLAG_NON_PAGED, bitmap_bytes, POOL_TAG_HMEM);
	kosm->hostmem_dirty_buf = ExAllocatePool2(POOL_FLAG_NON_PAGED, bitmap_bytes, POOL_TAG_HMEM);
	kosm->hostmem_owner = ExAllocatePool2(POOL_FLAG_NON_PAGED, owner_bytes, POOL_TAG_HMEM);
	if (!kosm->hostmem_used_buf || !kosm->hostmem_dirty_buf || !kosm->hostmem_owner) {
		if (kosm->hostmem_used_buf) {
			ExFreePoolWithTag(kosm->hostmem_used_buf, POOL_TAG_HMEM);
			kosm->hostmem_used_buf = NULL;
		}
		if (kosm->hostmem_dirty_buf) {
			ExFreePoolWithTag(kosm->hostmem_dirty_buf, POOL_TAG_HMEM);
			kosm->hostmem_dirty_buf = NULL;
		}
		if (kosm->hostmem_owner) {
			ExFreePoolWithTag(kosm->hostmem_owner, POOL_TAG_HMEM);
			kosm->hostmem_owner = NULL;
		}
		MmUnmapIoSpace(kosm->hostmem_va, (SIZE_T)reg_size);
		kosm->hostmem_va = NULL;
		goto record_off;
	}

	RtlInitializeBitMap(&kosm->hostmem_used, kosm->hostmem_used_buf, chunks);
	RtlInitializeBitMap(&kosm->hostmem_dirty, kosm->hostmem_dirty_buf, chunks);
	RtlClearAllBits(&kosm->hostmem_used);
	// Keep hostmem_dirty strictly for chunks touched in this kosm instance so
	// kosm_hostmem_stop() never faults untouched BAR 2 host RAM. If a prior
	// stop left retained chunks or started unclean, lazily zero each chunk on
	// its first allocation in this instance.
	RtlClearAllBits(&kosm->hostmem_dirty);
	kosm->hostmem_unclean_start =
		(InterlockedCompareExchange(&g_hostmem_retained_on_stop, 0, 0) != 0) ||
		(ruxnwddm_volatile_read(L"HostmemRetained") != 0);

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

static void hostmem_discard_range(RUXNWDDM_KOSM *kosm, ULONG chunk, ULONG chunks)
{
	ULONG64 off = (ULONG64)chunk << KOSM_HOSTMEM_SHIFT;
	ULONG64 rem = (ULONG64)chunks << KOSM_HOSTMEM_SHIFT;

	if (!kosm->bar)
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

static void hostmem_discard(RUXNWDDM_KOSM *kosm, ULONG chunk, ULONG chunks)
{
	if (!kosm->bar || InterlockedCompareExchange(&kosm->stopping, 0, 0))
		return;
	hostmem_discard_range(kosm, chunk, chunks);
}

void kosm_hostmem_stop(RUXNWDDM_KOSM *kosm)
{
	KIRQL irql;
	BOOLEAN wait_idle;
	BOOLEAN retained;
	PVOID va;
	ULONG64 size;
	ULONG total_chunks;
	ULONG *used_buf, *dirty_buf;
	ULONG64 *owner_buf;

	RTL_BITMAP used_bm = { 0 };
	BOOLEAN have_used;

	if (!kosm)
		return;
	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	kosm->hostmem_on = FALSE;
	wait_idle = kosm->hostmem_idle_init && kosm->hostmem_zeroing > 0;
	KeReleaseSpinLock(&kosm->hostmem_lock, irql);

	if (wait_idle)
		KeWaitForSingleObject(&kosm->hostmem_idle, Executive, KernelMode, FALSE, NULL);

	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	va = kosm->hostmem_va;
	size = kosm->hostmem_size;
	total_chunks = kosm->hostmem_total_chunks;
	used_buf = kosm->hostmem_used_buf;
	dirty_buf = kosm->hostmem_dirty_buf;
	owner_buf = kosm->hostmem_owner;
	kosm->hostmem_va = NULL;
	kosm->hostmem_used_buf = NULL;
	kosm->hostmem_dirty_buf = NULL;
	kosm->hostmem_owner = NULL;
	kosm->hostmem_size = 0;
	kosm->hostmem_total_chunks = 0;
	KeReleaseSpinLock(&kosm->hostmem_lock, irql);

	have_used = (used_buf != NULL && total_chunks != 0);
	if (have_used)
		RtlInitializeBitMap(&used_bm, used_buf, total_chunks);

	// Zero and discard every freed chunk dirtied by this instance before
	// unmapping BAR 2 so driver reload on the same VM boot cannot observe
	// stale data. Never zero or discard chunks still marked in use (live
	// userspace mappings or in-flight helper regions).
	// kosm->bar is still mapped when kosm_stop() calls kosm_hostmem_stop().
	if (va && dirty_buf && total_chunks) {
		RTL_BITMAP dirty_bm;
		ULONG chunk, run_start = 0, run_len = 0;

		RtlInitializeBitMap(&dirty_bm, dirty_buf, total_chunks);
		for (chunk = 0; chunk < total_chunks; chunk++) {
			if (!RtlCheckBit(&dirty_bm, chunk) ||
			    (have_used && RtlCheckBit(&used_bm, chunk))) {
				if (run_len) {
					hostmem_discard_range(kosm, run_start, run_len);
					run_len = 0;
				}
				continue;
			}
			RtlZeroMemory((PUCHAR)va + ((SIZE_T)chunk << KOSM_HOSTMEM_SHIFT),
				      (SIZE_T)KOSM_HOSTMEM_CHUNK);
			if (run_len && chunk == run_start + run_len) {
				run_len++;
			} else {
				if (run_len)
					hostmem_discard_range(kosm, run_start, run_len);
				run_start = chunk;
				run_len = 1;
			}
		}
		if (run_len)
			hostmem_discard_range(kosm, run_start, run_len);
	}
	retained = kosm->hostmem_unclean_start ||
		   (have_used && RtlNumberOfSetBits(&used_bm) > 0);
	if (retained) {
		InterlockedExchange(&g_hostmem_retained_on_stop, 1);
		ruxnwddm_volatile_set(L"HostmemRetained", 1);
	}

	if (va && size)
		MmUnmapIoSpace(va, (SIZE_T)size);
	if (used_buf)
		ExFreePoolWithTag(used_buf, POOL_TAG_HMEM);
	if (dirty_buf)
		ExFreePoolWithTag(dirty_buf, POOL_TAG_HMEM);
	if (owner_buf)
		ExFreePoolWithTag(owner_buf, POOL_TAG_HMEM);
}

// Pick a contiguous run of free 2 MiB chunks under hostmem_lock:
// 1. Prefer a run with no foreign-dirty chunks and at least one dirty chunk
//    owned by owner_id (reuses warm same-owner slabs without zeroing).
// 2. Otherwise prefer a completely clean/untouched run (no zeroing, no fault).
// 3. Otherwise fall back to the first free run (foreign-dirty chunks zeroed
//    outside the lock).
static ULONG hostmem_find_run(RUXNWDDM_KOSM *kosm, ULONG chunks, ULONG64 owner_id)
{
	ULONG total = kosm->hostmem_total_chunks;
	ULONG from = 0, clean_start = MAXULONG, any_start = MAXULONG;

	while (from < total) {
		ULONG run_start = 0;
		ULONG run_len = RtlFindNextForwardRunClear(&kosm->hostmem_used, from, &run_start);
		ULONG run_end, pos;

		// Use RtlFindNextForwardRunClear rather than RtlFindClearBits because
		// the latter rounds HintIndex down to an 8-bit boundary and can loop.
		if (run_len == 0)
			break;
		run_end = run_start + run_len;
		if (run_len < chunks) {
			from = run_end;
			continue;
		}
		if (any_start == MAXULONG)
			any_start = run_start;

		pos = run_start;
		while (pos <= run_end - chunks) {
			BOOLEAN has_same = FALSE;
			LONG64 bad_foreign = -1;
			ULONG i;

			for (i = chunks; i-- > 0; ) {
				ULONG idx = pos + i;

				if (!RtlCheckBit(&kosm->hostmem_dirty, idx)) {
					if (kosm->hostmem_unclean_start) {
						bad_foreign = (LONG64)i;
						break;
					}
					continue;
				}
				if (owner_id && kosm->hostmem_owner[idx] == owner_id) {
					has_same = TRUE;
				} else {
					bad_foreign = (LONG64)i;
					break;
				}
			}
			if (bad_foreign >= 0) {
				pos += (ULONG)bad_foreign + 1u;
				continue;
			}
			if (has_same)
				return pos;
			if (clean_start == MAXULONG)
				clean_start = pos;
			pos += chunks;
		}
		from = run_end;
	}
	return clean_start != MAXULONG ? clean_start : any_start;
}

NTSTATUS kosm_hostmem_alloc(RUXNWDDM_KOSM *kosm, ULONG64 size, ULONG64 owner_id,
			    ULONG *chunk_out, ULONG *chunks_out)
{
	ULONG chunks = (ULONG)((size + KOSM_HOSTMEM_CHUNK - 1ULL) >> KOSM_HOSTMEM_SHIFT);
	ULONG start, i, skipped = 0, zeroed = 0;
	ULONG64 *owner_buf;
	PVOID va;
	KIRQL irql;

	if (!chunks)
		return STATUS_INSUFFICIENT_RESOURCES;

	// Acquire hostmem_lock once for range selection, used/dirty updates, and
	// owner tagging; zeroing of foreign-dirty chunks runs outside the lock.
	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	if (!kosm->hostmem_on || !kosm->hostmem_va || !kosm->hostmem_used_buf ||
	    !kosm->hostmem_dirty_buf || !kosm->hostmem_owner ||
	    chunks > kosm->hostmem_total_chunks) {
		KeReleaseSpinLock(&kosm->hostmem_lock, irql);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	start = hostmem_find_run(kosm, chunks, owner_id);
	if (start == MAXULONG) {
		KeReleaseSpinLock(&kosm->hostmem_lock, irql);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	RtlSetBits(&kosm->hostmem_used, start, chunks);
	va = kosm->hostmem_va;
	owner_buf = kosm->hostmem_owner;
	for (i = 0; i < chunks; i++) {
		ULONG idx = start + i;

		if (!RtlCheckBit(&kosm->hostmem_dirty, idx)) {
			RtlSetBit(&kosm->hostmem_dirty, idx);
			if (kosm->hostmem_unclean_start) {
				// Prior stop retained chunks: lazily zero before use.
				owner_buf[idx] = KOSM_HOSTMEM_OWNER_NEED_ZERO;
				zeroed++;
			} else {
				// Fresh untouched chunk: leave unzeroed to avoid faulting host RAM.
				owner_buf[idx] = owner_id;
			}
		} else if (owner_id && owner_buf[idx] == owner_id) {
			// Same live owner reusing its own dirty chunk: skip zeroing.
			skipped++;
		} else {
			// Foreign-dirty chunk (or owner_id == 0): zero outside lock.
			owner_buf[idx] = KOSM_HOSTMEM_OWNER_NEED_ZERO;
			zeroed++;
		}
	}
	if (zeroed) {
		if (kosm->hostmem_zeroing++ == 0)
			KeClearEvent(&kosm->hostmem_idle);
	}
	KeReleaseSpinLock(&kosm->hostmem_lock, irql);

	// hostmem_used grants exclusive ownership of [start, start + chunks) and
	// hostmem_zeroing/hostmem_idle holds kosm_hostmem_stop() off until done.
	if (zeroed) {
		for (i = 0; i < chunks; i++) {
			ULONG idx = start + i;

			if (owner_buf[idx] == KOSM_HOSTMEM_OWNER_NEED_ZERO) {
				RtlZeroMemory((PUCHAR)va + ((SIZE_T)idx << KOSM_HOSTMEM_SHIFT),
					      (SIZE_T)KOSM_HOSTMEM_CHUNK);
				owner_buf[idx] = owner_id;
			}
		}
		KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
		if (--kosm->hostmem_zeroing == 0)
			KeSetEvent(&kosm->hostmem_idle, IO_NO_INCREMENT, FALSE);
		KeReleaseSpinLock(&kosm->hostmem_lock, irql);
	}

	kosm_count_add(kosm, &kosm->counts.hostmem_chunks, chunks);
	kosm_count_add(kosm, &kosm->counts.hostmem_bytes,
		       (LONG64)((ULONG64)chunks << KOSM_HOSTMEM_SHIFT));
	if (skipped)
		kosm_count_add(kosm, &kosm->counts.hostmem_zero_skipped, skipped);
	if (zeroed)
		kosm_count_add(kosm, &kosm->counts.hostmem_zeroed, zeroed);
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

void kosm_hostmem_free(RUXNWDDM_KOSM *kosm, ULONG chunk, ULONG chunks,
		       BOOLEAN discard, ULONG64 owner_id)
{
	KIRQL irql;
	BOOLEAN freed = FALSE;

	if (!kosm || !chunks)
		return;
	if (discard)
		hostmem_discard(kosm, chunk, chunks);
	// Keep hostmem_dirty and hostmem_owner set across free so same-owner reuse
	// skips zeroing while cross-owner reuse zeroes strictly for isolation.
	KeAcquireSpinLock(&kosm->hostmem_lock, &irql);
	if (kosm->hostmem_used_buf && chunk <= kosm->hostmem_total_chunks &&
	    chunks <= kosm->hostmem_total_chunks - chunk) {
		if (kosm->hostmem_owner) {
			ULONG i;

			for (i = 0; i < chunks; i++) {
				ULONG idx = chunk + i;

				if (kosm->hostmem_owner[idx] != owner_id)
					kosm->hostmem_owner[idx] = 0;
			}
		}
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
