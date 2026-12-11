// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Piece-table guest memory for KOSM_REGION_PAGES (Kosmodrom protocol 1.5+).
// Allocates separate 16 KiB aligned chunks via MmAllocatePagesForMdlEx so
// regions need neither a boot-time contiguous slab pool nor multi-megabyte
// contiguous RAM, coalesces adjacent chunks into runs, and hands the table
// of pieces to the host helper.

#include "pvg_kosm.h"

#define WIN_PAGES_PER_HOST	(KOSM_HOST_PAGE / PAGE_SIZE)
#define HIGHEST_KOSM_ADDRESS	((1ULL << 44) - 1)

static BOOLEAN pages_fit_host(PMDL mdl, ULONG64 size, ULONG *pieces_out)
{
	const PFN_NUMBER *pfns = MmGetMdlPfnArray(mdl);
	SIZE_T win_pages = (SIZE_T)(size / PAGE_SIZE);
	SIZE_T chunks = (SIZE_T)(size / KOSM_HOST_PAGE);
	SIZE_T c, k;
	ULONG pieces = 0;
	PFN_NUMBER prev_chunk = 0;

	if (MmGetMdlByteCount(mdl) != size || !chunks)
		return FALSE;
	for (c = 0; c < chunks; c++) {
		SIZE_T base = c * WIN_PAGES_PER_HOST;
		PFN_NUMBER first = pfns[base];

		if (base + WIN_PAGES_PER_HOST > win_pages || (first % WIN_PAGES_PER_HOST) != 0)
			return FALSE;
		for (k = 1; k < WIN_PAGES_PER_HOST; k++) {
			if (pfns[base + k] != pfns[base + k - 1] + 1)
				return FALSE;
		}
		if (((ULONG64)(first + WIN_PAGES_PER_HOST - 1) << PAGE_SHIFT) > HIGHEST_KOSM_ADDRESS)
			return FALSE;
		if (c == 0 || first != prev_chunk + WIN_PAGES_PER_HOST)
			pieces++;
		prev_chunk = first;
	}
	if (!pieces || pieces > KOSM_REGION_PIECES_MOST)
		return FALSE;
	*pieces_out = pieces;
	return TRUE;
}

static void fill_pieces(PMDL mdl, ULONG64 size, struct kosm_region_piece *out)
{
	const PFN_NUMBER *pfns = MmGetMdlPfnArray(mdl);
	SIZE_T chunks = (SIZE_T)(size / KOSM_HOST_PAGE);
	SIZE_T c;
	ULONG idx = 0;
	PFN_NUMBER prev_chunk = 0;

	for (c = 0; c < chunks; c++) {
		PFN_NUMBER first = pfns[c * WIN_PAGES_PER_HOST];

		if (c == 0 || first != prev_chunk + WIN_PAGES_PER_HOST) {
			out[idx].gpa = kosm_u64_make((ULONG64)first << PAGE_SHIFT);
			out[idx].pages = 1;
			out[idx].pad = 0;
			idx++;
		} else {
			out[idx - 1].pages++;
		}
		prev_chunk = first;
	}
}

NTSTATUS kosm_pages_table(PMDL mdl, ULONG64 size, RUXNWDDM_PAGES *table, ULONG *pieces)
{
	SIZE_T bytes;
	NTSTATUS st;

	if (!size || size % KOSM_HOST_PAGE || !pages_fit_host(mdl, size, pieces))
		return STATUS_INVALID_PARAMETER;
	bytes = (SIZE_T)KOSM_ALIGN_UP((ULONG64)*pieces * sizeof(struct kosm_region_piece),
				     KOSM_HOST_PAGE);
	st = ruxnwddm_alloc_pages(table, bytes);
	if (NT_SUCCESS(st))
		fill_pieces(mdl, size, table->va);
	return st;
}

NTSTATUS kosm_pages_alloc(ULONG64 size, MEMORY_CACHING_TYPE cache, PMDL *mdl_out,
			  RUXNWDDM_PAGES *table_out, ULONG *pieces_out)
{
	PHYSICAL_ADDRESS lowest, highest, chunk;
	PMDL mdl;
	NTSTATUS st;

	*mdl_out = NULL;
	*pieces_out = 0;
	RtlZeroMemory(table_out, sizeof(*table_out));

	lowest.QuadPart = 0;
	highest.QuadPart = (LONGLONG)HIGHEST_KOSM_ADDRESS;
	chunk.QuadPart = KOSM_HOST_PAGE;
	mdl = MmAllocatePagesForMdlEx(lowest, highest, chunk, (SIZE_T)size, cache,
				      MM_ALLOCATE_REQUIRE_CONTIGUOUS_CHUNKS |
				      MM_ALLOCATE_FULLY_REQUIRED);
	if (!mdl)
		return STATUS_INSUFFICIENT_RESOURCES;
	st = kosm_pages_table(mdl, size, table_out, pieces_out);
	if (!NT_SUCCESS(st)) {
		MmFreePagesFromMdl(mdl);
		ExFreePool(mdl);
		return st;
	}
	*mdl_out = mdl;
	return STATUS_SUCCESS;
}

NTSTATUS kosm_pages_map_user(PMDL mdl, MEMORY_CACHING_TYPE cache, PVOID *user_out)
{
	PVOID user = NULL;

	*user_out = NULL;
	__try {
		user = MmMapLockedPagesSpecifyCache(mdl, UserMode, cache, NULL, FALSE,
						    NormalPagePriority | MdlMappingNoExecute);
	} __except (EXCEPTION_EXECUTE_HANDLER) {
		user = NULL;
	}
	if (!user)
		return STATUS_INSUFFICIENT_RESOURCES;
	*user_out = user;
	return STATUS_SUCCESS;
}

void kosm_pages_unmap_user(PMDL mdl, PVOID *user, PEPROCESS owner)
{
	if (mdl && *user && PsGetCurrentProcess() == owner) {
		MmUnmapLockedPages(*user, mdl);
		*user = NULL;
	}
}

void kosm_pages_free(PMDL *mdl, RUXNWDDM_PAGES *table, BOOLEAN mapped_still)
{
	ruxnwddm_free_pages(table);
	if (*mdl && !mapped_still) {
		MmFreePagesFromMdl(*mdl);
		ExFreePool(*mdl);
		*mdl = NULL;
	}
}
