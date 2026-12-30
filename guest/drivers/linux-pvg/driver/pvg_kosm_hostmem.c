// SPDX-License-Identifier: GPL-2.0
/*
 * Kosmodrom: host-memory PCI BAR 2 window (KOSM_FEATURE_HOSTMEM_BAR).
 *
 * Regions of 2 MiB and above are backed by 2 MiB slabs carved from PCI BAR 2
 * (QEMU RAMBlock mapped Normal WB Cacheable via MEMREMAP_WB), avoiding Linux
 * guest RAM pressure and CMA reservations. Fresh slabs stay untouched so host
 * RAM is not faulted until written; dirty slabs reused by the same live
 * owner_id skip zeroing while cross-owner reuse zeroes strictly outside the
 * lock before returning to userspace. After all guest VMAs close and the host
 * retires the region, BAR 4 page 1 discard registers (DISCARD_OFF/DISCARD_LEN)
 * release host physical pages before the chunks return to the free bitmap.
 * Discard (MADV_FREE_REUSABLE) does not guarantee zeroed pages on reuse, so
 * hostmem_dirty and hostmem_owner stay set across free. On driver unload,
 * pvg_kosm_hostmem_fini() zeroes and discards every dirty chunk so a later
 * insmod on the same VM boot cannot read stale data.
 */

#include <linux/bitmap.h>
#include <linux/bitops.h>
#include <linux/err.h>
#include <linux/io.h>
#include <linux/ioport.h>
#include <linux/kernel.h>
#include <linux/limits.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/sched.h>
#include <linux/sizes.h>
#include <linux/slab.h>
#include <linux/string.h>

#include "pvg_kosm.h"

/* Sentinel stored in hostmem_owner[idx] while hostmem_used[idx] is set to
 * mark a foreign-dirty chunk that must be zeroed outside hostmem_lock. */
#define KOSM_HOSTMEM_OWNER_NEED_ZERO	U64_MAX

static bool kosm_hostmem = true;
module_param(kosm_hostmem, bool, 0644);
MODULE_PARM_DESC(kosm_hostmem,
		 "Back >=2 MiB Kosmodrom regions from PCI BAR 2 host memory (default on)");

bool pvg_kosm_hostmem_enabled(struct pvg_kosm *kosm)
{
	return READ_ONCE(kosm->hostmem_on) && READ_ONCE(kosm_hostmem);
}

void pvg_kosm_hostmem_refresh(struct pvg_kosm *kosm, u32 features)
{
	WRITE_ONCE(kosm->hostmem_on,
		   kosm->hostmem_size && (features & KOSM_FEATURE_HOSTMEM_BAR));
}

void pvg_kosm_hostmem_init(struct pvg_kosm *kosm)
{
	struct pci_dev *pdev = kosm->pvg->pdev;
	struct device *dev = &pdev->dev;
	resource_size_t bar_len;
	phys_addr_t bar_phys;
	u64 reg_size, chunks64;
	u32 chunks, features;

	spin_lock_init(&kosm->hostmem_lock);
	mutex_init(&kosm->discard_lock);

	bar_len = pci_resource_len(pdev, KOSM_HOSTMEM_BAR);
	bar_phys = pci_resource_start(pdev, KOSM_HOSTMEM_BAR);
	if (bar_len < KOSM_HOSTMEM_CHUNK || !bar_phys ||
	    !(pci_resource_flags(pdev, KOSM_HOSTMEM_BAR) & IORESOURCE_MEM))
		return;

	reg_size = readq(kosm->bar + KOSM_REG_HOSTMEM_SIZE);
	if (reg_size < KOSM_HOSTMEM_CHUNK || reg_size > (u64)bar_len ||
	    (reg_size & (KOSM_HOSTMEM_CHUNK - 1))) {
		dev_warn(dev,
			 "kosm: BAR %d len %pa mismatches HOSTMEM_SIZE %#llx: hostmem off\n",
			 KOSM_HOSTMEM_BAR, &bar_len, reg_size);
		return;
	}
	chunks64 = reg_size >> KOSM_HOSTMEM_SHIFT;
	if (!chunks64 || chunks64 > U32_MAX)
		return;
	chunks = (u32)chunks64;

	if (!devm_request_mem_region(dev, bar_phys, reg_size, "pvg-kosm-hostmem")) {
		dev_warn(dev, "kosm: failed to request BAR %d hostmem region\n",
			 KOSM_HOSTMEM_BAR);
		return;
	}
	kosm->hostmem_va = devm_memremap(dev, bar_phys, reg_size, MEMREMAP_WB);
	if (IS_ERR(kosm->hostmem_va)) {
		dev_warn(dev, "kosm: devm_memremap(MEMREMAP_WB) BAR %d failed: %ld\n",
			 KOSM_HOSTMEM_BAR, PTR_ERR(kosm->hostmem_va));
		kosm->hostmem_va = NULL;
		devm_release_mem_region(dev, bar_phys, reg_size);
		return;
	}
	kosm->hostmem_used = devm_bitmap_zalloc(dev, chunks, GFP_KERNEL);
	kosm->hostmem_dirty = devm_bitmap_zalloc(dev, chunks, GFP_KERNEL);
	kosm->hostmem_owner = devm_kcalloc(dev, chunks,
					   sizeof(*kosm->hostmem_owner),
					   GFP_KERNEL);
	if (!kosm->hostmem_used || !kosm->hostmem_dirty || !kosm->hostmem_owner) {
		if (kosm->hostmem_used)
			devm_kfree(dev, kosm->hostmem_used);
		if (kosm->hostmem_dirty)
			devm_kfree(dev, kosm->hostmem_dirty);
		if (kosm->hostmem_owner)
			devm_kfree(dev, kosm->hostmem_owner);
		kosm->hostmem_used = NULL;
		kosm->hostmem_dirty = NULL;
		kosm->hostmem_owner = NULL;
		devm_memunmap(dev, kosm->hostmem_va);
		kosm->hostmem_va = NULL;
		devm_release_mem_region(dev, bar_phys, reg_size);
		return;
	}

	kosm->hostmem_phys = bar_phys;
	kosm->hostmem_size = reg_size;
	kosm->hostmem_total_chunks = chunks;
	features = READ_ONCE(kosm->dev->caps.features);
	pvg_kosm_hostmem_refresh(kosm, features);
	dev_info(dev, "kosm: BAR %d hostmem %llu MiB (%u x 2 MiB chunks), %s\n",
		 KOSM_HOSTMEM_BAR, reg_size >> 20, chunks,
		 READ_ONCE(kosm->hostmem_on) ? "active" : "standby (helper lacks feature)");
}

/*
 * Pick a contiguous run of @chunks free 2 MiB slabs under hostmem_lock:
 * 1. Prefer a run with no foreign-dirty chunks and at least one dirty chunk
 *    already owned by @owner_id (avoids memset and keeps the working set warm).
 * 2. Otherwise prefer a completely clean/untouched run (avoids memset and
 *    avoids faulting host RAM).
 * 3. Otherwise fall back to the first free run (foreign-dirty chunks will be
 *    zeroed outside the lock).
 */
static unsigned long kosm_hostmem_find_run(struct pvg_kosm *kosm, u32 chunks,
					   u64 owner_id)
{
	u32 total = kosm->hostmem_total_chunks;
	unsigned long from = 0, clean_start = total, any_start = total;

	while (from < total) {
		unsigned long pos = bitmap_find_next_zero_area(kosm->hostmem_used,
							       total, from,
							       chunks, 0);
		bool has_same = false;
		s64 bad_foreign = -1;
		u32 i;

		if (pos >= total)
			break;
		if (any_start == total)
			any_start = pos;

		for (i = chunks; i-- > 0; ) {
			u32 idx = (u32)pos + i;

			if (!test_bit(idx, kosm->hostmem_dirty))
				continue;
			if (owner_id && kosm->hostmem_owner[idx] == owner_id) {
				has_same = true;
			} else {
				bad_foreign = i;
				break;
			}
		}
		if (bad_foreign >= 0) {
			from = pos + (unsigned long)bad_foreign + 1;
			continue;
		}
		if (has_same)
			return pos;
		if (clean_start == total)
			clean_start = pos;
		from = pos + chunks;
	}
	return clean_start < total ? clean_start : any_start;
}

int pvg_kosm_hostmem_alloc(struct pvg_kosm *kosm, u64 size, u64 owner_id,
			   u32 *chunk_out, u32 *chunks_out)
{
	u32 chunks = (u32)((size + KOSM_HOSTMEM_CHUNK - 1) >> KOSM_HOSTMEM_SHIFT);
	u32 skipped = 0, zeroed = 0, i;
	unsigned long flags, start;

	if (!chunks || !kosm->hostmem_used || !kosm->hostmem_owner ||
	    chunks > kosm->hostmem_total_chunks)
		return -ENOSPC;

	spin_lock_irqsave(&kosm->hostmem_lock, flags);
	start = kosm_hostmem_find_run(kosm, chunks, owner_id);
	if (start >= kosm->hostmem_total_chunks) {
		spin_unlock_irqrestore(&kosm->hostmem_lock, flags);
		return -ENOSPC;
	}
	bitmap_set(kosm->hostmem_used, start, chunks);
	for (i = 0; i < chunks; i++) {
		u32 idx = (u32)start + i;

		if (!test_and_set_bit(idx, kosm->hostmem_dirty)) {
			/* Fresh untouched chunk: leave unzeroed to avoid faulting host RAM. */
			kosm->hostmem_owner[idx] = owner_id;
		} else if (owner_id && kosm->hostmem_owner[idx] == owner_id) {
			/* Same live owner reusing its own dirty chunk: skip memset. */
			skipped++;
		} else {
			/* Foreign-dirty chunk (or owner_id == 0): zero outside lock. */
			kosm->hostmem_owner[idx] = KOSM_HOSTMEM_OWNER_NEED_ZERO;
			zeroed++;
		}
	}
	spin_unlock_irqrestore(&kosm->hostmem_lock, flags);

	/*
	 * Setting hostmem_used grants exclusive ownership of [start, start + chunks);
	 * no other caller reads or modifies hostmem_owner[idx] until free clears used.
	 */
	if (zeroed) {
		for (i = 0; i < chunks; i++) {
			u32 idx = (u32)start + i;

			if (kosm->hostmem_owner[idx] == KOSM_HOSTMEM_OWNER_NEED_ZERO) {
				memset((u8 *)kosm->hostmem_va +
				       ((u64)idx << KOSM_HOSTMEM_SHIFT),
				       0, KOSM_HOSTMEM_CHUNK);
				kosm->hostmem_owner[idx] = owner_id;
				cond_resched();
			}
		}
	}

	kosm_count(kosm, &kosm->counts.hostmem_chunks, chunks);
	kosm_count(kosm, &kosm->counts.hostmem_bytes,
		   (u64)chunks << KOSM_HOSTMEM_SHIFT);
	if (skipped)
		kosm_count(kosm, &kosm->counts.hostmem_zero_skipped, skipped);
	if (zeroed)
		kosm_count(kosm, &kosm->counts.hostmem_zeroed, zeroed);
	*chunk_out = (u32)start;
	*chunks_out = chunks;
	return 0;
}

static void kosm_hostmem_discard_range(struct pvg_kosm *kosm, u32 chunk,
				       u32 chunks)
{
	u64 off = (u64)chunk << KOSM_HOSTMEM_SHIFT;
	u64 rem = (u64)chunks << KOSM_HOSTMEM_SHIFT;

	if (!kosm->bar)
		return;
	while (rem) {
		u64 step = min_t(u64, rem, KOSM_HOSTMEM_DISCARD_MAX);

		mutex_lock(&kosm->discard_lock);
		writeq(off, kosm->bar + KOSM_REG_DISCARD_OFF);
		writeq(step, kosm->bar + KOSM_REG_DISCARD_LEN);
		mutex_unlock(&kosm->discard_lock);
		off += step;
		rem -= step;
	}
}

static void kosm_hostmem_discard(struct pvg_kosm *kosm, u32 chunk, u32 chunks)
{
	if (!kosm->bar || READ_ONCE(kosm->leaving))
		return;
	kosm_hostmem_discard_range(kosm, chunk, chunks);
}

void pvg_kosm_hostmem_fini(struct pvg_kosm *kosm)
{
	unsigned long chunk, run_start = 0, flags;
	u32 total, run_len = 0;

	if (!kosm || !kosm->hostmem_va || !kosm->hostmem_dirty)
		return;
	/*
	 * Zero and discard every dirty 2 MiB chunk on driver unload so a later
	 * insmod on the same VM boot cannot observe stale bytes, while leaving
	 * clean chunks untouched.
	 */
	WRITE_ONCE(kosm->hostmem_on, false);
	total = kosm->hostmem_total_chunks;
	for (chunk = find_first_bit(kosm->hostmem_dirty, total);
	     chunk < total;
	     chunk = find_next_bit(kosm->hostmem_dirty, total, chunk + 1)) {
		memset((u8 *)kosm->hostmem_va +
		       ((u64)chunk << KOSM_HOSTMEM_SHIFT),
		       0, KOSM_HOSTMEM_CHUNK);
		if (run_len && chunk == run_start + run_len) {
			run_len++;
		} else {
			if (run_len)
				kosm_hostmem_discard_range(kosm, (u32)run_start,
							   run_len);
			run_start = chunk;
			run_len = 1;
		}
		cond_resched();
	}
	if (run_len)
		kosm_hostmem_discard_range(kosm, (u32)run_start, run_len);
	spin_lock_irqsave(&kosm->hostmem_lock, flags);
	bitmap_zero(kosm->hostmem_dirty, total);
	if (kosm->hostmem_owner)
		memset(kosm->hostmem_owner, 0,
		       (size_t)total * sizeof(*kosm->hostmem_owner));
	spin_unlock_irqrestore(&kosm->hostmem_lock, flags);
}

void pvg_kosm_hostmem_free(struct pvg_kosm *kosm, u32 chunk, u32 chunks,
			   bool discard, u64 owner_id)
{
	unsigned long flags;
	u32 i;

	if (!chunks || !kosm->hostmem_used)
		return;
	if (discard)
		kosm_hostmem_discard(kosm, chunk, chunks);
	/*
	 * Keep hostmem_dirty and hostmem_owner set across free so same-owner
	 * reuse skips zeroing while cross-owner reuse zeroes strictly.
	 */
	spin_lock_irqsave(&kosm->hostmem_lock, flags);
	if (kosm->hostmem_owner && chunk <= kosm->hostmem_total_chunks &&
	    chunks <= kosm->hostmem_total_chunks - chunk) {
		for (i = 0; i < chunks; i++) {
			u32 idx = chunk + i;

			if (WARN_ON_ONCE(kosm->hostmem_owner[idx] != owner_id))
				kosm->hostmem_owner[idx] = 0;
		}
	}
	bitmap_clear(kosm->hostmem_used, chunk, chunks);
	spin_unlock_irqrestore(&kosm->hostmem_lock, flags);
	kosm_count(kosm, &kosm->counts.hostmem_chunks, -(s64)chunks);
	kosm_count(kosm, &kosm->counts.hostmem_bytes,
		   -(s64)((u64)chunks << KOSM_HOSTMEM_SHIFT));
}

int pvg_kosm_hostmem_mmap(struct pvg_kosm *kosm,
			  const struct pvg_kosm_region *region,
			  struct vm_area_struct *vma,
			  unsigned long bytes)
{
	phys_addr_t phys = kosm->hostmem_phys +
			   ((u64)region->hostmem_chunk << KOSM_HOSTMEM_SHIFT);

	/* Map Normal WB Cacheable (vma->vm_page_prot); never ioremap/WC. */
	return remap_pfn_range(vma, vma->vm_start, PHYS_PFN(phys),
			       bytes, vma->vm_page_prot);
}
