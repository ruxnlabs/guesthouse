// SPDX-License-Identifier: GPL-2.0-or-later
/* Finds the nvfwd device, and makes the device nodes and /proc/driver/nvidia. */
#include <linux/cdev.h>
#include <linux/device.h>
#include <linux/io.h>
#include <linux/module.h>
#include <linux/proc_fs.h>
#include <linux/seq_file.h>
#include "kernel_compat.h"
#include "nvfwd_guest.h"

#define NV_MAJOR 195
/* The guest build passes the version of the host driver it was built for. */
#ifndef NV_VERSION
#define NV_VERSION "unknown"
#endif

static int proc_version(struct seq_file *m, void *v)
{
	seq_puts(m, "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  " NV_VERSION "  Forwarded\n"
		    "GCC version:  forwarded\n");
	return 0;
}

static int proc_params(struct seq_file *m, void *v)
{
	seq_puts(m, "ModifyDeviceFiles: 0\nDeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 438\n");
	return 0;
}

/*
 * The kinds of call the device has turned down since the VM started, one line each, as the host's calls.log
 * has them. A refused control comes back as a status inside a call that succeeded, so nothing else in the
 * guest shows it. nvfwd-check reads this.
 */
static int proc_refused(struct seq_file *m, void *v)
{
	int slot = slot_get();
	struct nvfwd_req *r = slot_req(slot);
	long rc;

	r->op = NVFWD_OP_REFUSED;
	r->fdid = 0;
	kick(slot);
	rc = r->ret;
	if (rc > 0)
		seq_write(m, (u8 *)r + NVFWD_HDR_SIZE, min_t(long, rc, NVFWD_REFUSED_MAX * NVFWD_REFUSED_LINE));
	else if (rc == -ENOSYS)
		seq_puts(m, "unknown: this QEMU can't say\n");
	slot_put(slot);
	return 0;
}

static struct proc_dir_entry *proc_root;

static void proc_setup(void)
{
	proc_root = proc_mkdir("driver/nvidia", NULL);
	if (!proc_root)
		return;
	proc_create_single("version", 0444, proc_root, proc_version);
	proc_create_single("params", 0444, proc_root, proc_params);
	proc_create_single("nvfwd-refused", 0444, proc_root, proc_refused);
}

/* ---- probe ---- */

static char *nv_devnode(const struct device *dev, umode_t *mode)
{
	if (mode)
		*mode = 0666;
	return NULL;
}

static struct cdev cdev_nv, cdev_uvm;

/*
 * A device that wakes waiting files has a bitmap in BAR1 and an MSI. Without either, waiters ask again
 * on a timer, as with a device from before the wake, so nothing here fails the probe.
 */
static void wake_setup(struct pci_dev *pdev)
{
	resource_size_t len = pci_resource_len(pdev, NVFWD_WAKE_BAR);

	if (!(readl(nv.mmio + NVFWD_REG_FEATURES) & NVFWD_FEATURE_WAKE) || len < NVFWD_WAKE_FILES / 8)
		return;
	nv.wake_bits = memremap(pci_resource_start(pdev, NVFWD_WAKE_BAR), len, MEMREMAP_WB);
	if (!nv.wake_bits)
		return;
	/* Bits left from before a reboot name files that are gone. */
	memset(nv.wake_bits, 0, NVFWD_WAKE_FILES / 8);
	/* The MSI is a write the device makes, so it has to be a bus master. */
	pci_set_master(pdev);
	if (pci_alloc_irq_vectors(pdev, 1, 1, PCI_IRQ_MSI) < 1)
		goto unmap;
	if (devm_request_irq(&pdev->dev, pci_irq_vector(pdev, 0), nvf_wake_irq, 0, "nvfwd", NULL)) {
		/* MSI off again, so the device doesn't watch files for a guest that asks on its timer. */
		pci_free_irq_vectors(pdev);
		goto unmap;
	}
	nv.wake = true;
	dev_info(&pdev->dev, "the device wakes waiting files\n");
	return;
unmap:
	memunmap(nv.wake_bits);
	nv.wake_bits = NULL;
}

static int nvf_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
	dev_t uvm_dev;
	int rc;

	nv.fops = &nvf_fops;
	rc = pcim_enable_device(pdev);
	if (rc)
		return rc;
	nv.mmio = pci_iomap(pdev, 0, 0);
	nv.slots = memremap(pci_resource_start(pdev, 2), pci_resource_len(pdev, 2), MEMREMAP_WB);
	nv.win_base = pci_resource_start(pdev, 4);
	nv.win_size = pci_resource_len(pdev, 4);
	nv.dev = &pdev->dev;
	if (!nv.mmio || !nv.slots || !nv.win_base)
		return -ENODEV;
	if (readl(nv.mmio) != NVFWD_MAGIC)
		return -ENODEV;
	dev_info(&pdev->dev, "window %llx size %llx\n", (u64)nv.win_base, nv.win_size);
	sema_init(&nv.free, NVFWD_SLOTS);
	spin_lock_init(&nv.lock);
	init_waitqueue_head(&nv.pollq);
	hrtimer_setup(&nv.poll_timer, poll_tick, CLOCK_MONOTONIC, HRTIMER_MODE_REL);
	/* Before the device nodes, so every file opened knows whether it is woken. */
	wake_setup(pdev);

	rc = register_chrdev_region(MKDEV(NV_MAJOR, 0), 256, "nvidia-frontend");
	if (rc)
		return rc;
	cdev_init(&cdev_nv, &nvf_fops);
	rc = cdev_add(&cdev_nv, MKDEV(NV_MAJOR, 0), 256);
	if (rc)
		return rc;
	rc = alloc_chrdev_region(&uvm_dev, 0, 2, "nvidia-uvm");
	if (rc)
		return rc;
	nv.uvm_major = MAJOR(uvm_dev);
	cdev_init(&cdev_uvm, &nvf_fops);
	rc = cdev_add(&cdev_uvm, uvm_dev, 2);
	if (rc)
		return rc;
	nv.cls = class_create("nvidia");
	if (IS_ERR(nv.cls))
		return PTR_ERR(nv.cls);
	nv.cls->devnode = nv_devnode;
	device_create(nv.cls, NULL, MKDEV(NV_MAJOR, 255), NULL, "nvidiactl");
	device_create(nv.cls, NULL, MKDEV(NV_MAJOR, 0), NULL, "nvidia0");
	device_create(nv.cls, NULL, MKDEV(NV_MAJOR, 254), NULL, "nvidia-modeset");
	device_create(nv.cls, NULL, uvm_dev, NULL, "nvidia-uvm");
	proc_setup();
	return 0;
}

static const struct pci_device_id nvf_ids[] = {
	{ PCI_DEVICE(0x1234, 0x11ea) },
	{ }
};
MODULE_DEVICE_TABLE(pci, nvf_ids);

static struct pci_driver nvf_driver = {
	.name = "nvfwd",
	.id_table = nvf_ids,
	.probe = nvf_probe,
};

static int __init nvf_init(void)
{
	return pci_register_driver(&nvf_driver);
}
module_init(nvf_init);

MODULE_VERSION(NV_VERSION);
