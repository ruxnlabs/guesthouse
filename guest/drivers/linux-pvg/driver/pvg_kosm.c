// SPDX-License-Identifier: GPL-2.0
/*
 * Kosmodrom, the second way to the Mac's GPU: a process's KosmicKrisp
 * writes its records into memory the Mac's helper reads in place (Mesa's
 * src/kosmickrisp/bridge/remote/PROTOCOL.md; the bytes are kosm_protocol.h
 * beside this file, a copy of Mesa's, protocol version 1.9). The guest
 * kernel's part is pvg_kosm*.c; this file is the device:
 *
 *  - at probe, BAR 4 of the PCI function (QEMU's pvg-fwd has it when the
 *    helper takes Kosmodrom): the device page and the kernel block are
 *    allocated, their addresses written to the BAR's registers and SETUP
 *    sent; the helper fills the device page and writes magic last, which is
 *    waited for a bounded time once a boot (W0). Without BAR 4, or without
 *    an answer, there is no Kosmodrom and the driver is what it was;
 *  - the kernel ring, which announces contexts and regions to the helper;
 *  - MSI vector 2: the helper raises it after completing commits when
 *    ctx_wait says that someone sleeps; QEMU raises it when the helper has
 *    gone and writes helper_state GONE into the device page first;
 *  - the reaper, the time limit of exported fences, sysfs' kosm and
 *    debugfs' lines.
 *
 * pvg_kosm_display.c has the display over the kernel ring: its flips, and
 * with protocol 1.8 its cursor, its mode list and the rest of its frames.
 *
 * pvg_kosm_file.c has the ioctls that open a context and make regions of
 * contiguous guest memory (CMA through the DMA interface), and mmap of the
 * context block, the regions, the device page and the doorbell page;
 * pvg_kosm_wait.c has waits, fences and gates.
 *
 * What the kernel reads of what the helper writes (PROTOCOL.md section 9,
 * since 1.1): kring_tail (checked against its own head and tail), in
 * kosm_kernel_ctx completed[], values_seq, consumed, state and the two
 * answers free_done and closed (compared, never an index or a size), and
 * the device page's magic, version, helper_state and helper_epoch, at probe
 * its caps' features for the display's bits, and for the display shown_seq
 * and show_refused of the kernel block (compared only) and its mode list
 * (each mode checked). Event
 * slots and compl_head are read from the process's own block, for that
 * process's waits only.
 */

#include <linux/delay.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/jiffies.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/sysfs.h>

#include "pvg_kosm.h"

static unsigned int kosm_mode = 1;
module_param_named(kosm, kosm_mode, uint, 0444);
MODULE_PARM_DESC(kosm, "Kosmodrom, the second way to the Mac's GPU, where the device has it: 1 on (default), 0 off");

/* ------------------------------------------------------------------------ */
/* The helper and the kernel ring. */

/* The helper's two answers (since 1.1): frees let go in order, and the close. */
static u64 kosm_kctx_free_done(struct pvg_kosm_ctx *ctx)
{
	return READ_ONCE(ctx->kctx->free_done);
}

static bool kosm_kctx_closed(struct pvg_kosm_ctx *ctx)
{
	return READ_ONCE(ctx->kctx->closed) == ctx->open_serial;
}

bool kosm_helper_gone(struct pvg_kosm *kosm)
{
	if (READ_ONCE(kosm->gone))
		return true;
	if (READ_ONCE(kosm->dev->helper_state) == KOSM_HELPER_GONE ||
	    READ_ONCE(kosm->dev->helper_epoch) != kosm->helper_epoch) {
		WRITE_ONCE(kosm->gone, true);
		return true;
	}
	return false;
}

/* Whether a program can open a context now: what the sysfs file calls up. */
bool pvg_kosm_up(struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;

	return kosm && !kosm_helper_gone(kosm);
}

/* The doorbell, for the kernel ring: only when the helper says it sleeps. */
void kosm_ring_doorbell(struct pvg_kosm *kosm)
{
	smp_mb();
	if (READ_ONCE(kosm->dev->helper_sleeping)) {
		writel(1, kosm->bar);
		kosm_count(kosm, &kosm->counts.doorbells, 1);
	}
}

/*
 * One record into the kernel ring; *end is the ring position after it. A
 * record never wraps: a PAD of length 0 fills the rest. Waits for room a
 * bounded time, then the helper counts as gone.
 */
int kosm_kring_put(struct pvg_kosm *kosm, const void *record, u32 bytes, u64 *end)
{
	struct kosm_kernel_block *kb = kosm->kb;
	unsigned long until = jiffies + msecs_to_jiffies(KOSM_ROOM_WAIT_MS);
	bool waited = false;
	u64 head, tail, need;
	u32 at;

	if (WARN_ON(!bytes || bytes % 4 || bytes > KOSM_KRING_SIZE / 2))
		return -EINVAL;
	mutex_lock(&kosm->kring_lock);
	head = kosm->kring_head;
	at = head & (KOSM_KRING_SIZE - 1);
	need = bytes + (at + bytes > KOSM_KRING_SIZE ? KOSM_KRING_SIZE - at : 0);
	for (;;) {
		if (kosm_helper_gone(kosm)) {
			mutex_unlock(&kosm->kring_lock);
			return -ENODEV;
		}
		tail = smp_load_acquire(&kb->kring_tail);
		if (tail < kosm->kring_tail || tail > head) {
			dev_warn_ratelimited(&kosm->pvg->pdev->dev,
					     "kosm: the helper's kring_tail %llu is outside %llu..%llu\n",
					     tail, kosm->kring_tail, head);
			WRITE_ONCE(kosm->gone, true);
			continue;
		}
		kosm->kring_tail = tail;
		if (head - tail + need <= KOSM_KRING_SIZE)
			break;
		if (!waited) {
			kosm_count(kosm, &kosm->counts.kring_room_waits, 1);
			waited = true;
		}
		kosm_ring_doorbell(kosm);
		if (time_after(jiffies, until)) {
			mutex_unlock(&kosm->kring_lock);
			return -EBUSY;
		}
		usleep_range(50, 200);
	}
	if (at + bytes > KOSM_KRING_SIZE) {
		*(u32 *)(kosm->kring + at) = KOSM_HDR(KOSM_OP_PAD, 0, 0);
		head += KOSM_KRING_SIZE - at;
		at = 0;
	}
	memcpy(kosm->kring + at, record, bytes);
	head += bytes;
	kosm->kring_head = head;
	smp_store_release(&kb->kring_head, head);
	if (end)
		*end = head;
	kosm_count(kosm, &kosm->counts.kring_records, 1);
	mutex_unlock(&kosm->kring_lock);
	kosm_ring_doorbell(kosm);
	return 0;
}

/* ------------------------------------------------------------------------ */
/* Vector 2. */

static void kosm_mark_gone(struct pvg_kosm *kosm)
{
	unsigned long flags;
	unsigned int i;

	WRITE_ONCE(kosm->gone, true);
	spin_lock_irqsave(&kosm->ctx_lock, flags);
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		struct pvg_kosm_ctx *ctx = kosm->ctx[i];

		if (!ctx)
			continue;
		WRITE_ONCE(ctx->hdr->state, KOSM_STATE_HELPER_GONE);
		kosm_ctx_wake(ctx, -ENODEV);
	}
	spin_unlock_irqrestore(&kosm->ctx_lock, flags);
	mod_delayed_work(system_wq, &kosm->reap_work, 0);
}

/*
 * Vector 2. It carries no data: every context someone waits in is woken and
 * checks again. QEMU raises it too when the helper has gone, with
 * helper_state GONE in the device page.
 */
static irqreturn_t pvg_kosm_irq(int irq, void *data)
{
	struct pvg_kosm *kosm = data;
	unsigned int i, woken = 0;

	if (kosm_helper_gone(kosm)) {
		kosm_count(kosm, &kosm->counts.irqs, 1);
		kosm_mark_gone(kosm);
		return IRQ_HANDLED;
	}
	pvg_kosm_display_irq(kosm);
	pvg_kosm_surfaces_irq(kosm);
	if (!list_empty(&kosm->reap))
		mod_delayed_work(system_wq, &kosm->reap_work, 0);
	spin_lock(&kosm->ctx_lock);
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		struct pvg_kosm_ctx *ctx = kosm->ctx[i];

		if (!ctx || !(READ_ONCE(kosm->kb->ctx_wait[i]) & ~KOSM_WAIT_CLOSE))
			continue;
		kosm_ctx_wake(ctx, 0);
		woken++;
	}
	spin_unlock(&kosm->ctx_lock);
	spin_lock(&kosm->counts_lock);
	kosm->counts.irqs++;
	kosm->counts.woken += woken;
	spin_unlock(&kosm->counts_lock);
	return IRQ_HANDLED;
}

/* ------------------------------------------------------------------------ */
/* The reaper, and the time limit of exported fences. */

/*
 * The reaper: drops the helper's hold on regions and contexts it has let go
 * (its answers in kosm_kernel_ctx), or on everything once it has gone.
 */
static void kosm_reap(struct work_struct *work)
{
	struct pvg_kosm *kosm = container_of(to_delayed_work(work), struct pvg_kosm, reap_work);
	bool gone = kosm_helper_gone(kosm);
	LIST_HEAD(done);
	struct list_head *pos, *next;
	bool left;

	spin_lock(&kosm->reap_lock);
	list_for_each_safe(pos, next, &kosm->reap) {
		struct kosm_reap *entry = list_entry(pos, struct kosm_reap, link);
		bool let_go = gone;

		if (!let_go && entry->kind == KOSM_REAP_CONTEXT) {
			let_go = kosm_kctx_closed(container_of(entry, struct pvg_kosm_ctx, reap));
		} else if (!let_go) {
			struct pvg_kosm_region *region =
				container_of(entry, struct pvg_kosm_region, reap);

			/* A closed context's frees are all done: the helper answers
			 * closed only after it let every region go. */
			let_go = kosm_kctx_free_done(region->ctx) >= region->free_seq ||
				 kosm_kctx_closed(region->ctx);
		}
		if (let_go)
			list_move_tail(pos, &done);
	}
	left = !list_empty(&kosm->reap);
	spin_unlock(&kosm->reap_lock);

	list_for_each_safe(pos, next, &done) {
		struct kosm_reap *entry = list_entry(pos, struct kosm_reap, link);

		list_del_init(pos);
		if (entry->kind == KOSM_REAP_CONTEXT) {
			kref_put(&container_of(entry, struct pvg_kosm_ctx, reap)->ref, kosm_ctx_free);
		} else {
			struct pvg_kosm_region *region =
				container_of(entry, struct pvg_kosm_region, reap);
			struct pvg_kosm_ctx *ctx = region->ctx;
			unsigned long flags;

			spin_lock_irqsave(&ctx->wait_lock, flags);
			ctx->reaping--;
			if (!ctx->closed)
				kosm_ctx_wait_bits(ctx);
			spin_unlock_irqrestore(&ctx->wait_lock, flags);
			kref_put(&region->ref, kosm_region_free);
		}
	}
	if (left)
		schedule_delayed_work(&kosm->reap_work, msecs_to_jiffies(KOSM_REAP_MS));
}

void kosm_reap_add(struct pvg_kosm *kosm, struct kosm_reap *entry)
{
	spin_lock(&kosm->reap_lock);
	list_add_tail(&entry->link, &kosm->reap);
	spin_unlock(&kosm->reap_lock);
	schedule_delayed_work(&kosm->reap_work, msecs_to_jiffies(KOSM_REAP_MS));
}

/* Exported fences have a time limit. */
static void kosm_fence_limit(struct work_struct *work)
{
	struct pvg_kosm *kosm = container_of(to_delayed_work(work), struct pvg_kosm, fence_work);
	unsigned long flags, limit = msecs_to_jiffies(KOSM_FENCE_LIMIT_MS);
	bool any = false;
	unsigned int i;

	spin_lock_irqsave(&kosm->ctx_lock, flags);
	for (i = 0; i < KOSM_MAX_CONTEXTS; i++) {
		struct pvg_kosm_ctx *ctx = kosm->ctx[i];
		struct pvg_kosm_fence *first;
		bool late;

		if (!ctx)
			continue;
		spin_lock(&ctx->wait_lock);
		first = list_first_entry_or_null(&ctx->fences, struct pvg_kosm_fence, link);
		late = first && time_after(jiffies, first->made + limit);
		any |= first != NULL;
		if (late) {
			WRITE_ONCE(ctx->hdr->error, KOSM_ERR_TIMEOUT);
			WRITE_ONCE(ctx->hdr->state, KOSM_STATE_LOST);
			spin_lock(&kosm->counts_lock);
			kosm->counts.fences_late += ctx->fence_count;
			spin_unlock(&kosm->counts_lock);
			kosm_ctx_signal_locked(ctx, -ETIMEDOUT);
		}
		spin_unlock(&ctx->wait_lock);
		if (late)
			wake_up_all(&ctx->wq);
	}
	spin_unlock_irqrestore(&kosm->ctx_lock, flags);
	if (any)
		schedule_delayed_work(&kosm->fence_work, msecs_to_jiffies(1000));
}

/* ------------------------------------------------------------------------ */
/* Probe. */

static void kosm_free_blocks(struct pvg_kosm *kosm)
{
	pvg_free_pages(kosm->kb_pages, KOSM_KBLOCK_BYTES);
	pvg_free_pages(kosm->dev_pages, KOSM_HOST_PAGE);
}

int pvg_kosm_probe(struct pvg_device *pvg)
{
	struct pci_dev *pdev = pvg->pdev;
	struct pvg_kosm *kosm;
	unsigned long until;
	u32 status;
	int ret;

	if (!kosm_mode || pci_resource_len(pdev, KOSM_BAR) < 2 * KOSM_BAR_PAGE)
		return 0;
	if (pvg->vectors <= KOSM_VECTOR) {
		dev_info(&pdev->dev, "kosm: BAR 4 but %u MSI vectors: no kosm\n", pvg->vectors);
		return 0;
	}
	kosm = devm_kzalloc(&pdev->dev, sizeof(*kosm), GFP_KERNEL);
	if (!kosm)
		return -ENOMEM;
	kosm->pvg = pvg;
	kosm->bar = pcim_iomap_region(pdev, KOSM_BAR, "pvg-kosm");
	if (IS_ERR(kosm->bar))
		return PTR_ERR(kosm->bar);
	kosm->doorbell_phys = pci_resource_start(pdev, KOSM_BAR);
	if (readl(kosm->bar + KOSM_REG_ID) != KOSM_ID_VALUE)
		return 0;
	/*
	 * The firmware's picture on the device with Kosmodrom alone lies in
	 * guest memory the helper reads: turned off, so that the helper reads
	 * no more of memory that is the kernel's again.
	 */
	if (pvg->kosm_only && pvg->firmware)
		writel(0, kosm->bar + KOSM_REG_FB_ON);
	status = readl(kosm->bar + KOSM_REG_STATUS);
	if (!(status & KOSM_STATUS_READY) || (status & KOSM_STATUS_GONE)) {
		dev_info(&pdev->dev, "kosm: the helper does not take it (status %#x)\n", status);
		return 0;
	}
	/* Regions come from CMA above 4 GiB as well. */
	ret = dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(64));
	if (ret)
		return ret;

	kosm->dev_pages = pvg_alloc_pages(pvg, KOSM_HOST_PAGE);
	kosm->kb_pages = pvg_alloc_pages(pvg, KOSM_KBLOCK_BYTES);
	if (!kosm->dev_pages || !kosm->kb_pages) {
		kosm_free_blocks(kosm);
		return -ENOMEM;
	}
	kosm->dev = page_address(kosm->dev_pages);
	kosm->kb = page_address(kosm->kb_pages);
	kosm->kring = (u8 *)kosm->kb + KOSM_KRING_OFFSET;
	kosm->kb->magic = KOSM_MAGIC;
	kosm->kb->version = KOSM_VERSION;
	kosm->kb->kring_offset = KOSM_KRING_OFFSET;
	kosm->kb->kring_size = KOSM_KRING_SIZE;
	mutex_init(&kosm->kring_lock);
	mutex_init(&kosm->lock);
	spin_lock_init(&kosm->ctx_lock);
	spin_lock_init(&kosm->reap_lock);
	spin_lock_init(&kosm->counts_lock);
	INIT_LIST_HEAD(&kosm->reap);
	INIT_DELAYED_WORK(&kosm->reap_work, kosm_reap);
	INIT_DELAYED_WORK(&kosm->fence_work, kosm_fence_limit);

	kosm->irq = pci_irq_vector(pdev, KOSM_VECTOR);
	ret = request_irq(kosm->irq, pvg_kosm_irq, 0, "pvg-kosm", kosm);
	if (ret) {
		kosm_free_blocks(kosm);
		return ret;
	}

	/* The helper's answer: the device page's magic, written last (W0). */
	wmb();
	writeq(page_to_phys(kosm->kb_pages), kosm->bar + KOSM_REG_KBLOCK);
	writeq(KOSM_KBLOCK_BYTES, kosm->bar + KOSM_REG_KBLOCK_SIZE);
	writeq(page_to_phys(kosm->dev_pages), kosm->bar + KOSM_REG_DEVPAGE);
	writel(1, kosm->bar + KOSM_REG_SETUP);
	until = jiffies + msecs_to_jiffies(KOSM_MAGIC_WAIT_MS);
	while (smp_load_acquire(&kosm->dev->magic) != KOSM_MAGIC) {
		if (time_after(jiffies, until)) {
			dev_warn(&pdev->dev, "kosm: no answer from the helper in %u ms: no kosm\n",
				 KOSM_MAGIC_WAIT_MS);
			goto none;
		}
		usleep_range(500, 1000);
	}
	kosm->helper_version = READ_ONCE(kosm->dev->version);
	kosm->helper_epoch = READ_ONCE(kosm->dev->helper_epoch);
	if (kosm->helper_version >> 16 != KOSM_VERSION_MAJOR) {
		dev_warn(&pdev->dev, "kosm: the helper speaks %u.%u, this driver %u.%u: no kosm\n",
			 kosm->helper_version >> 16, kosm->helper_version & 0xffff,
			 KOSM_VERSION_MAJOR, KOSM_VERSION_MINOR);
		goto none;
	}
	pvg_kosm_display_init(kosm);
	pvg_kosm_surfaces_init(kosm);
	pvg->kosm = kosm;
	dev_info(&pdev->dev, "kosm: up, helper %u.%u, epoch %u%s, answered in %u ms\n",
		 kosm->helper_version >> 16, kosm->helper_version & 0xffff, kosm->helper_epoch,
		 kosm->display_all ? (kosm->surfaces ? ", can be the whole display and keep surfaces" :
				      ", can be the whole display") :
		 kosm->display ? ", shows surfaces" : "",
		 jiffies_to_msecs(jiffies - (until - msecs_to_jiffies(KOSM_MAGIC_WAIT_MS))));
	return 0;

none:
	/* The helper may still write the pages it was told of: they are kept. */
	free_irq(kosm->irq, kosm);
	return 0;
}

void pvg_kosm_remove(struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;

	if (!kosm)
		return;
	/* While vector 2 still comes: the helper's last answers. */
	pvg_kosm_surfaces_exit(kosm);
	free_irq(kosm->irq, kosm);
	cancel_delayed_work_sync(&kosm->fence_work);
	cancel_delayed_work_sync(&kosm->reap_work);
	pvg_kosm_display_exit(kosm);
	/*
	 * Files are closed by now (DRM keeps the module while one is open).
	 * What the helper still held stays: it may write it.
	 */
	pvg->kosm = NULL;
}

/* ------------------------------------------------------------------------ */
/*
 * The function's sysfs file kosm, which anyone may read: "up" while a
 * program can open a context, "gone" once the helper has gone, "off" when
 * there is no Kosmodrom. A wrapper that starts a program on Kosmodrom reads
 * it, and leaves the program on the device unless it says "up".
 */

static ssize_t kosm_show(struct device *dev, struct device_attribute *attr, char *buf)
{
	struct pvg_device *pvg = dev_get_drvdata(dev);
	struct pvg_kosm *kosm = pvg ? pvg->kosm : NULL;

	if (!kosm)
		return sysfs_emit(buf, "off\n");
	return sysfs_emit(buf, "%s\n", kosm_helper_gone(kosm) ? "gone" : "up");
}
static DEVICE_ATTR_RO(kosm);

static struct attribute *pvg_kosm_attrs[] = {
	&dev_attr_kosm.attr,
	NULL,
};

static const struct attribute_group pvg_kosm_group = {
	.attrs = pvg_kosm_attrs,
};

/* The driver core makes them after probe and takes them away before remove. */
const struct attribute_group *pvg_kosm_groups[] = {
	&pvg_kosm_group,
	NULL,
};

/* ------------------------------------------------------------------------ */
/* debugfs' lines (the file kosm). */

/* A context's regions by kind: what a program holds, and of what. */
static void kosm_show_ctx(struct seq_file *m, struct pvg_kosm *kosm, unsigned int index)
{
	u64 data = 0, streams = 0, pieces = 0, surfaces = 0;
	unsigned int count = 0, runs = 0, i;
	struct pvg_kosm_ctx *ctx;
	unsigned long flags;

	spin_lock_irqsave(&kosm->ctx_lock, flags);
	ctx = kosm->ctx[index];
	if (ctx)
		kref_get(&ctx->ref);
	spin_unlock_irqrestore(&kosm->ctx_lock, flags);
	if (!ctx)
		return;
	mutex_lock(&ctx->lock);
	for (i = 1; i < KOSM_REGIONS; i++) {
		struct pvg_kosm_region *region = ctx->regions[i];

		if (!region)
			continue;
		count++;
		if (region->obj) {
			surfaces += region->size;
			continue;
		}
		if (region->flags & KOSM_REGION_STREAMS)
			streams += region->size;
		else
			data += region->size;
		if (region->pieces.count) {
			pieces += region->size;
			runs += region->pieces.count;
		}
	}
	mutex_unlock(&ctx->lock);
	seq_printf(m, "kosm: context %u pid %d: %u regions, data %llu streams %llu surfaces %llu bytes; in pieces %llu bytes in %u runs; block %u bytes in %u runs\n",
		   index, ctx->pid, count, data, streams, surfaces, pieces, runs, ctx->size,
		   ctx->pieces.count);
	kref_put(&ctx->ref, kosm_ctx_free);
}

void pvg_kosm_show(struct seq_file *m, struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;
	struct pvg_kosm_counts c;
	unsigned int open;

	if (!kosm) {
		seq_puts(m, "kosm: off\n");
		return;
	}
	spin_lock_irq(&kosm->counts_lock);
	c = kosm->counts;
	spin_unlock_irq(&kosm->counts_lock);
	mutex_lock(&kosm->lock);
	open = bitmap_weight(kosm->used, KOSM_MAX_CONTEXTS);
	mutex_unlock(&kosm->lock);
	seq_printf(m, "kosm: helper %u.%u epoch %u%s, contexts %u, kring head %llu tail %llu\n",
		   kosm->helper_version >> 16, kosm->helper_version & 0xffff, kosm->helper_epoch,
		   kosm_helper_gone(kosm) ? " GONE" : "", open,
		   kosm->kring_head, READ_ONCE(kosm->kb->kring_tail));
	seq_printf(m, "kosm: irqs %llu woken %llu, waits %llu slept %llu timeouts %llu, kernel doorbells %llu\n",
		   c.irqs, c.woken, c.waits, c.slept, c.timeouts, c.doorbells);
	seq_printf(m, "kosm: regions %llu (%llu bytes now, %llu refused), kring records %llu room waits %llu, fences %llu late %llu\n",
		   c.regions, c.region_bytes, c.region_fails, c.kring_records,
		   c.kring_room_waits, c.fences, c.fences_late);
	seq_printf(m, "kosm: allocations retried %llu won %llu, refused at once %llu, contexts ended with their owner %llu\n",
		   c.alloc_retried, c.alloc_won, c.alloc_full, c.owner_ends);
	seq_printf(m, "kosm: in pieces %llu bytes now in %llu runs (%llu regions so far), pieces not had %llu\n",
		   c.piece_bytes, c.pieces, c.piece_regions, c.piece_fails);
	seq_printf(m, "kosm: the Mac holds %llu bytes for all contexts, %llu of them private\n",
		   READ_ONCE(kosm->dev->allocated_bytes), READ_ONCE(kosm->dev->private_bytes));
	pvg_kosm_display_debug(m, kosm);
	pvg_kosm_surfaces_debug(m, kosm);
	for (open = 0; open < KOSM_MAX_CONTEXTS; open++)
		kosm_show_ctx(m, kosm, open);
}
