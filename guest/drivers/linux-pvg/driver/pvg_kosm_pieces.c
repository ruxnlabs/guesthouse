// SPDX-License-Identifier: GPL-2.0
/*
 * Kosmodrom: a region's memory in pieces. A region used to be one stretch of
 * contiguous guest memory, which only CMA gives in the sizes a game asks
 * for: a reservation on the kernel's command line, lost to the rest of the
 * guest, too small for one game and too large for the next, and refused now
 * and then while page cache sits in it. Here a region is as many runs of
 * pages as the page allocator has at hand, 2 MiB each where it has them and
 * down to one of the Mac's pages (16 KiB) where it has not. The helper is
 * told of them in a table (KOSM_REGION_PAGES, kosm_protocol.h) and shows
 * them to Metal as one range; a process gets them mapped in a row.
 *
 * The table is the kernel's own memory and its only record of the runs:
 * each entry is one allocation, a power of two of pages.
 */

#include <linux/log2.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/sched/signal.h>
#include <linux/sizes.h>
#include <linux/slab.h>
#include <linux/vmalloc.h>

#include "pvg_kosm.h"

/*
 * 2: regions and context blocks are made of pieces when the helper takes
 * them (protocol 1.5). 1: regions only. 0: contiguous memory as before,
 * which needs CMA. Read at each region and each open, so it can be turned
 * while programs run; what was made before stays as it is.
 */
static unsigned int kosm_pieces_mode = 2;
module_param_named(kosm_pieces, kosm_pieces_mode, uint, 0644);
MODULE_PARM_DESC(kosm_pieces, "Kosmodrom memory from any free pages, not from CMA: 2 regions and context blocks (default), 1 regions, 0 neither");

/* The largest run asked for: more would seldom be had, and 2 MiB is 32 runs in 64 MiB. */
#define KOSM_PIECE_BYTES_MOST	SZ_2M

/* 0, 1 (regions) or 2 (context blocks too). */
unsigned int kosm_pieces_wanted(struct pvg_kosm *kosm)
{
	return (kosm->helper_version & 0xffff) >= 5 ? READ_ONCE(kosm_pieces_mode) : 0;
}

static void kosm_pieces_give_back(const struct kosm_region_piece *list, u32 count)
{
	u32 i;

	for (i = 0; i < count; i++)
		__free_pages(pfn_to_page(PHYS_PFN(kosm_u64_get(list[i].gpa))),
			     get_order((u64)list[i].pages * KOSM_HOST_PAGE));
}

/*
 * Pages for size bytes, zeroed, in as few runs as are to be had without
 * making the caller wait for compaction: large runs are asked for once and
 * given up at the first refusal, the smallest is waited for as any
 * allocation is (but fails rather than have a program killed for it).
 */
int kosm_pieces_alloc(u64 size, struct kosm_pieces *out)
{
	const unsigned int least = get_order(KOSM_HOST_PAGE);
	unsigned int most = max_t(unsigned int, get_order(KOSM_PIECE_BYTES_MOST), least);
	const u64 room = min_t(u64, size >> (PAGE_SHIFT + least), KOSM_REGION_PIECES_MOST);
	struct kosm_region_piece *list;
	u64 left = size;
	u32 count = 0;
	size_t bytes;

	/* A kernel whose pages are larger than the Mac's: only whole pages. */
	if (!size || (size & (PAGE_SIZE - 1)) || (size & (KOSM_HOST_PAGE - 1)))
		return -EINVAL;
	list = kvmalloc_array(room, sizeof(*list), GFP_KERNEL);
	if (!list)
		return -ENOMEM;
	while (left) {
		unsigned int order = min_t(unsigned int, most, ilog2(left >> PAGE_SHIFT));
		gfp_t gfp = GFP_KERNEL | __GFP_ZERO | __GFP_NOWARN;
		struct page *page;

		if (count == room)
			goto err;		/* more runs than a table holds */
		gfp |= order > least ? __GFP_NORETRY : __GFP_RETRY_MAYFAIL;
		page = alloc_pages(gfp, order);
		if (!page) {
			if (order <= least || fatal_signal_pending(current))
				goto err;
			most = order - 1;
			continue;
		}
		list[count].gpa = kosm_u64_make(page_to_phys(page));
		list[count].pages = (PAGE_SIZE << order) / KOSM_HOST_PAGE;
		list[count].pad = 0;
		count++;
		left -= PAGE_SIZE << order;
	}

	/* The table the helper reads: contiguous, on a page of the Mac's. */
	bytes = ALIGN((size_t)count * sizeof(*list), KOSM_HOST_PAGE);
	out->table_order = max_t(unsigned int, get_order(bytes), least);
	out->table_pages = alloc_pages(GFP_KERNEL | __GFP_ZERO | __GFP_NOWARN | __GFP_RETRY_MAYFAIL,
				       out->table_order);
	if (!out->table_pages)
		goto err;
	out->table = page_address(out->table_pages);
	memcpy(out->table, list, (size_t)count * sizeof(*list));
	out->count = count;
	kvfree(list);
	return 0;

err:
	kosm_pieces_give_back(list, count);
	kvfree(list);
	return -ENOMEM;
}

void kosm_pieces_free(struct kosm_pieces *pieces)
{
	if (!pieces->count)
		return;
	kosm_pieces_give_back(pieces->table, pieces->count);
	__free_pages(pieces->table_pages, pieces->table_order);
	pieces->count = 0;
}

/* The first bytes of the pieces, in a row, at the start of a mapping. */
int kosm_pieces_mmap(const struct kosm_pieces *pieces, struct vm_area_struct *vma,
		     unsigned long bytes, pgprot_t prot)
{
	unsigned long at = vma->vm_start;
	u32 i;

	for (i = 0; i < pieces->count && bytes; i++) {
		unsigned long part = min_t(u64, bytes, (u64)pieces->table[i].pages * KOSM_HOST_PAGE);
		int ret = remap_pfn_range(vma, at, PHYS_PFN(kosm_u64_get(pieces->table[i].gpa)),
					  part, prot);

		if (ret)
			return ret;
		at += part;
		bytes -= part;
	}
	return bytes ? -EINVAL : 0;
}

/*
 * The pieces in a row in the kernel's own addresses, for a context block,
 * whose header and event slots the kernel reads and writes. vunmap() ends it.
 */
void *kosm_pieces_vmap(const struct kosm_pieces *pieces, u64 size)
{
	unsigned int count = size >> PAGE_SHIFT, at = 0;
	struct page **pages;
	void *addr;
	u32 i;

	pages = kvmalloc_array(count, sizeof(*pages), GFP_KERNEL);
	if (!pages)
		return NULL;
	for (i = 0; i < pieces->count; i++) {
		struct page *page = pfn_to_page(PHYS_PFN(kosm_u64_get(pieces->table[i].gpa)));
		unsigned int run = ((u64)pieces->table[i].pages * KOSM_HOST_PAGE) >> PAGE_SHIFT, k;

		for (k = 0; k < run && at < count; k++)
			pages[at++] = page + k;
	}
	addr = at == count ? vmap(pages, count, VM_MAP, PAGE_KERNEL) : NULL;
	kvfree(pages);
	return addr;
}
