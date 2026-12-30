// SPDX-License-Identifier: GPL-2.0-or-later
/* The device nodes: open, close, poll, mmap, and handing an ioctl to the code for its kind. */
#include <linux/ioctl.h>
#include <linux/mm.h>
#include <linux/mman.h>
#include <linux/poll.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <linux/xarray.h>
#include "nvfwd_guest.h"

#define NV_MAJOR 195
#define WAKE_WORD_BITS 64

/* How soon a waiter asks again when the device can't wake it. */
static unsigned long poll_ns = 20000;
module_param(poll_ns, ulong, 0644);

/* The files the device's interrupt can wake, by the id the device gave each. */
static DEFINE_XARRAY_FLAGS(wake_files, XA_FLAGS_LOCK_IRQ);

static long nvf_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct nvf_file *nf = file->private_data;

	if (_IOC_TYPE(cmd) == 'S')
		return show_ioctl(nf, cmd, arg);

	if (nf->kind == NVFWD_DEV_UVM)
		return uvm_ioctl(nf, cmd, arg);
	return rm_ioctl(nf, cmd, arg);
}

static int nvf_release(struct inode *inode, struct file *file);

static int nvf_open_kind(struct file *file, int kind)
{
	struct nvf_file *nf = kzalloc(sizeof(*nf), GFP_KERNEL);
	struct nvfwd_req *r;
	int slot, rc;

	if (!nf)
		return -ENOMEM;
	slot = slot_get();
	r = slot_req(slot);
	r->op = NVFWD_OP_OPEN;
	r->a0 = kind;
	r->a1 = !!(file->f_flags & O_NONBLOCK);
	kick(slot);
	rc = r->ret;
	slot_put(slot);
	if (rc < 0) {
		kfree(nf);
		return rc;
	}
	nf->fdid = rc;
	nf->kind = kind;
	init_waitqueue_head(&nf->pollq);
	/*
	 * A file the interrupt can't find is asked about on the timer, as on a device without the wake.
	 * So is one opened non-blocking, which the device doesn't watch.
	 */
	nf->woken = nv.wake && !(file->f_flags & O_NONBLOCK) && nf->fdid < NVFWD_WAKE_FILES &&
		    !xa_err(xa_store_irq(&wake_files, nf->fdid, nf, GFP_KERNEL));
	file->private_data = nf;
	if (kind == NVFWD_DEV_UVM) {
		rc = uvm_file_opened(nf);
		if (rc) {
			nvf_release(NULL, file);
			return rc;
		}
	}
	return 0;
}

#ifndef NV_VERSION
#define NV_VERSION "unknown"
#endif

#define KMS_ALLOC_DEVICE 0
#define KMS_FREE_DEVICE 1
#define KMS_REPLY_AT 624 /* where the reply starts in NvKmsAllocDeviceParams */

/*
 * NvKmsAllocDeviceParams for each driver branch, from its nvkms-api.h. Branch 620 took subDeviceMask
 * out of the reply, so the parameters are 8 bytes shorter and the fields after it moved up.
 */
struct kms_branch {
	const char *version_start;
	u32 params_bytes;
	u32 reply[5]; /* the reply's first words: status, device handle, then what the branch has */
};
static const struct kms_branch kms_branches[] = {
	{ "615.", 1448, { 0 /* success */, 1 /* handle */, 1 /* subDeviceMask */, 0 /* heads */, 0 /* disps */ } },
	{ "620.", 1440, { 0 /* success */, 1 /* handle */, 0 /* heads */, 0 /* disps */, 0 } },
};

static const struct kms_branch *kms_branch(void)
{
	size_t i;

	for (i = 0; i < ARRAY_SIZE(kms_branches); i++)
		if (!strncmp(NV_VERSION, kms_branches[i].version_start, strlen(kms_branches[i].version_start)))
			return &kms_branches[i];
	return NULL;
}

/* /dev/nvidia-modeset never reaches the host. It answers for a device with no displays, and logs the rest. */
static long kms_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	const struct kms_branch *branch = kms_branch();
	struct { u32 cmd, size; u64 address; } p;

	if (copy_from_user(&p, (void __user *)arg, sizeof(p)))
		return -EFAULT;
	pr_info_ratelimited("nvfwd: modeset ioctl %x size %x\n", p.cmd, p.size);
	if (branch && p.cmd == KMS_ALLOC_DEVICE && p.size == branch->params_bytes) {
		static u8 zero[1448 - KMS_REPLY_AT];
		void __user *reply = u64_to_user_ptr(p.address + KMS_REPLY_AT);

		if (copy_to_user(reply, zero, branch->params_bytes - KMS_REPLY_AT) ||
		    copy_to_user(reply, branch->reply, sizeof(branch->reply)))
			return -EFAULT;
		return 0;
	}
	if (p.cmd == KMS_FREE_DEVICE)
		return 0;
	return -ENOTTY;
}

static const struct file_operations kms_fops = {
	.owner = THIS_MODULE,
	.unlocked_ioctl = kms_ioctl,
};

static int nvf_open(struct inode *inode, struct file *file)
{
	if (imajor(inode) == NV_MAJOR && iminor(inode) == 254) {
		file->f_op = &kms_fops;
		return 0;
	}
	return nvf_open_kind(file, imajor(inode) == nv.uvm_major ? NVFWD_DEV_UVM :
			     iminor(inode) == 255 ? NVFWD_DEV_CTL : NVFWD_DEV_GPU);
}

static int nvf_release(struct inode *inode, struct file *file)
{
	struct nvf_file *nf = file->private_data;
	int slot;
	struct nvfwd_req *r;

	/* Before the close, as after it the device may give this id to the next file opened. */
	if (nf->woken)
		xa_erase_irq(&wake_files, nf->fdid);
	slot = slot_get();
	r = slot_req(slot);
	r->op = NVFWD_OP_CLOSE;
	r->fdid = nf->fdid;
	kick(slot);
	slot_put(slot);
	pins_check();
	show_file_closed(nf);
	uvm_file_closed(nf);
	kfree(nf);
	return 0;
}

enum hrtimer_restart poll_tick(struct hrtimer *t)
{
	wake_up_all(&nv.pollq);
	return HRTIMER_NORESTART;
}

/*
 * The device sets a file's bit once the host's file is ready, and then interrupts. Each word is taken
 * whole, so a bit set while this runs is either in a word taken here or brings another interrupt.
 */
irqreturn_t nvf_wake_irq(int irq, void *unused)
{
	unsigned int word;

	for (word = 0; word < NVFWD_WAKE_FILES / WAKE_WORD_BITS; word++) {
		u64 ready;

		if (!READ_ONCE(nv.wake_bits[word]))
			continue;
		ready = xchg(&nv.wake_bits[word], 0);
		/* Held while waking, so a file can't be freed under it: release takes it out first. */
		xa_lock(&wake_files);
		for (; ready; ready &= ready - 1) {
			struct nvf_file *nf = xa_load(&wake_files, word * WAKE_WORD_BITS + __ffs64(ready));

			if (nf) {
				atomic_inc(&nf->wakes);
				wake_up_all(&nf->pollq);
			}
		}
		xa_unlock(&wake_files);
	}
	/* The vector is ours alone. One that finds no bits came after an earlier run took them. */
	return IRQ_HANDLED;
}

static __poll_t nvf_poll(struct file *file, poll_table *pt)
{
	struct nvf_file *nf = file->private_data;
	int slot, rc;
	struct nvfwd_req *r;
	unsigned int wakes = 0;
	/* A file the device turned down once is asked about with POLL and the timer from then on. */
	bool arm = nf->woken && !READ_ONCE(nf->arm_refused);

	/* A file the device wakes waits on the shared queue as well, for when the device can't watch it. */
	if (nf->woken)
		poll_wait(file, &nf->pollq, pt);
	poll_wait(file, &nv.pollq, pt);
	if (arm) {
		/*
		 * The device has watched the file since an ask that found nothing, and hasn't woken it
		 * since, so nothing has come. Asking again would be a VM exit for the same answer, and a
		 * program with many files in one poll() has all of them asked each time one wakes.
		 * The wait is on the queue already, so a wake from here on still reaches it.
		 */
		if (READ_ONCE(nf->armed)) {
			smp_rmb();
			if (READ_ONCE(nf->armed_at) == (unsigned int)atomic_read(&nf->wakes))
				return 0;
		}
		/* Before the ask: a wake while it runs makes this count stale, and the next poll asks. */
		wakes = atomic_read_acquire(&nf->wakes);
	}
	slot = slot_get();
	r = slot_req(slot);
	r->op = arm ? NVFWD_OP_POLL_ARM : NVFWD_OP_POLL;
	r->fdid = nf->fdid;
	r->a0 = POLLIN | POLLPRI | POLLOUT;
	kick(slot);
	rc = r->ret;
	slot_put(slot);
	/*
	 * For an armed ask 0 means the device watches the file now, and an error that it couldn't.
	 * -EOPNOTSUPP is a file the device doesn't watch at all, which it says only when nothing is ready.
	 */
	if (arm && rc == 0) {
		WRITE_ONCE(nf->armed_at, wakes);
		smp_wmb();
		WRITE_ONCE(nf->armed, true);
	} else if (arm) {
		WRITE_ONCE(nf->armed, false);
		if (rc == -EOPNOTSUPP)
			WRITE_ONCE(nf->arm_refused, true);
	}
	if (rc < 0 || (rc == 0 && !arm))
		hrtimer_start(&nv.poll_timer, ns_to_ktime(poll_ns), HRTIMER_MODE_REL);
	return rc > 0 ? (__force __poll_t)rc : 0;
}

/* ---- mmap ---- */

static void map_open(struct vm_area_struct *vma)
{
	struct nvf_map *m = vma->vm_private_data;

	refcount_inc(&m->refs);
}

int map_unmap(struct nvf_map *m)
{
	int slot = slot_get(), rc;
	struct nvfwd_req *r;

	r = slot_req(slot);
	r->op = NVFWD_OP_MUNMAP;
	r->a0 = m->off;
	r->a1 = m->len;
	r->a2 = m->uvm;
	r->a3 = m->addr;
	kick(slot);
	rc = r->ret;
	slot_put(slot);
	return rc;
}

/* One the host refuses to unmap keeps its part of the window there, so no other can get it. */
static void map_drop(struct nvf_map *m)
{
	if (m->uvm) {
		uvm_unmap(m);
		return;
	}
	if (map_unmap(m))
		pr_warn_ratelimited("nvfwd: the host kept a mapping of the card's at %llx\n", m->off);
	kfree(m);
}

static void map_close(struct vm_area_struct *vma)
{
	struct nvf_map *m = vma->vm_private_data;

	if (!refcount_dec_and_test(&m->refs))
		return;
	if (m->uvm)
		uvm_map_closed(vma, m);
	else
		map_drop(m);
}

static const struct vm_operations_struct map_ops = {
	.open = map_open,
	.close = map_close,
};

static pgprot_t host_prot(pgprot_t prot, u64 caching)
{
	if (caching == NVFWD_MAP_CACHED)
		return prot;
	if (caching == NVFWD_MAP_WRITE_COMBINED)
		return pgprot_writecombine(prot);
	return pgprot_noncached(prot);
}

/*
 * The last step of a mapping. When it fails, the kernel has taken back the pages it had set up, and drops the
 * area without calling close. So only an area that has all its pages gets one, and the host unmaps any other here.
 */
static int map_pages(struct vm_area_struct *vma, struct nvf_map *m, pgprot_t prot)
{
	int rc = remap_pfn_range(vma, vma->vm_start, (nv.win_base + m->off) >> PAGE_SHIFT, m->len, prot);

	if (rc) {
		map_drop(m);
		return rc;
	}
	vma->vm_private_data = m;
	vma->vm_ops = &map_ops;
	return 0;
}

static int nvf_mmap(struct file *file, struct vm_area_struct *vma)
{
	struct nvf_file *nf = file->private_data;
	struct nvf_map *m;
	struct nvfwd_req *r;
	u64 len = vma->vm_end - vma->vm_start, off;
	u32 caching = (nf->map_flags >> 23) & 7;
	int slot, rc;
	u64 host_caching;
	pgprot_t prot;

	m = kzalloc(sizeof(*m), GFP_KERNEL);
	if (!m)
		return -ENOMEM;
	if (nf->kind == NVFWD_DEV_UVM)
		uvm_addresses_take(vma->vm_start, len);
	slot = slot_get();
	r = slot_req(slot);
	r->op = NVFWD_OP_MMAP;
	r->fdid = nf->fdid;
	r->a0 = len;
	r->a1 = ((vma->vm_flags & VM_READ) ? PROT_READ : 0) | ((vma->vm_flags & VM_WRITE) ? PROT_WRITE : 0);
	r->a2 = vma->vm_pgoff;
	r->a3 = nf->kind == NVFWD_DEV_UVM;
	kick(slot);
	rc = r->ret;
	off = r->a3;
	host_caching = r->a2;
	slot_put(slot);
	if (rc) {
		if (nf->kind == NVFWD_DEV_UVM)
			uvm_addresses_give(vma->vm_start, len);
		kfree(m);
		return rc;
	}
	refcount_set(&m->refs, 1);
	m->off = off;
	m->len = len;
	m->uvm = nf->kind == NVFWD_DEV_UVM;
	m->addr = vma->vm_start;
	if (m->uvm) {
		vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP | VM_DONTCOPY);
		return map_pages(vma, m, vma->vm_page_prot);
	}
	vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
	/* A mapping made without write stays so: the host maps its side with the same protection. */
	if (!(vma->vm_flags & VM_WRITE))
		vm_flags_clear(vma, VM_MAYWRITE);
	/*
	 * Mapped as the host maps it. KVM makes the card's memory uncached for a guest that maps it cached,
	 * so this is what lets a write to it go at the speed it does on the host.
	 */
	if (host_caching & NVFWD_MAP_KNOWN)
		prot = host_prot(vma->vm_page_prot, host_caching & NVFWD_MAP_CACHING_MASK);
	/*
	 * An older QEMU: the map call's flags, 0 cached, 1 uncached, 2 write combined, 5 write back,
	 * 6 default, 7 uncached weak.
	 */
	else if (caching == 2)
		prot = pgprot_writecombine(vma->vm_page_prot);
	else if (caching == 0 || caching == 5 || (caching == 6 && nf->kind == NVFWD_DEV_CTL))
		prot = vma->vm_page_prot;
	else
		prot = pgprot_noncached(vma->vm_page_prot);
	pr_info_ratelimited("nvfwd: mmap kind %d len %llx caching %u flags %x host %llx\n", nf->kind, len, caching,
			    nf->map_flags, host_caching);
	return map_pages(vma, m, prot);
}

const struct file_operations nvf_fops = {
	.owner = THIS_MODULE,
	.open = nvf_open,
	.release = nvf_release,
	.unlocked_ioctl = nvf_ioctl,
	.poll = nvf_poll,
	.mmap = nvf_mmap,
};
