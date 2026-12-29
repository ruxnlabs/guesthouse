// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * What the parts of the guest's nvidia module share. The module is a stand-in for nvidia.ko: real
 * /dev/nvidiactl, /dev/nvidia0 and /dev/nvidia-uvm nodes whose calls go to the host's driver through
 * QEMU's nvfwd device. It is named nvidia so that /sys/module/nvidia and /proc/modules look right to
 * the user-mode driver.
 */
#ifndef NVFWD_GUEST_H
#define NVFWD_GUEST_H

#include <linux/fs.h>
#include <linux/hrtimer.h>
#include <linux/interrupt.h>
#include <linux/list.h>
#include <linux/pci.h>
#include <linux/semaphore.h>
#include <linux/wait.h>
#include "nvfwd_proto.h"

#define ESC_RM_ALLOC_MEMORY 0x27
#define ESC_RM_FREE 0x29
#define ESC_RM_CONTROL 0x2a
#define ESC_RM_ALLOC 0x2b
#define ESC_RM_MAP_MEMORY 0x4e
#define ESC_RM_VID_HEAP_CONTROL 0x4a
#define ESC_RM_IDLE_CHANNELS 0x41
#define ESC_REGISTER_FD 201
#define ESC_ALLOC_OS_EVENT 206
#define ESC_FREE_OS_EVENT 207
#define ESC_XFER 211
#define CLASS_OS_DESCRIPTOR 0x71
#define CLASS_OS_EVENT 0x79
#define CLASS_EVENT 0x5

struct nvf_file {
	u32 fdid;
	int kind;
	u32 map_flags; /* NVOS33 flags of the last mapping aimed at this file */
	int uvm_process; /* its place in uvm_processes */
	wait_queue_head_t pollq; /* woken by the device's interrupt, when nv.wake */
	bool woken; /* the interrupt can find this file, see nvf_wake_irq() */
	atomic_t wakes; /* the interrupt's wakes of this file so far */
	/* An ask found nothing and left the device watching, at this many wakes: see nvf_poll(). */
	bool armed;
	unsigned int armed_at;
	bool arm_refused; /* the device doesn't watch this file: POLL and the timer, see nvf_poll() */
	struct uvm_space *space; /* of a file of UVM's */
};

struct nvf_map {
	refcount_t refs;
	u64 off, len, addr;
	int uvm;
	struct list_head kept; /* and tries: see uvm_unmap() */
	int tries;
};

struct nvf_state {
	void __iomem *mmio;
	u8 *slots;
	resource_size_t win_base;
	u64 win_size;
	struct semaphore free;
	spinlock_t lock;
	unsigned long used;
	wait_queue_head_t pollq; /* every file's waiters, for a device that can't wake them itself */
	struct hrtimer poll_timer;
	u64 *wake_bits; /* BAR1: the ids of files the device found ready */
	bool wake; /* the device wakes waiting files, NVFWD_FEATURE_WAKE */
	struct class *cls;
	int uvm_major;
	struct device *dev;
	const struct file_operations *fops; /* how a guest file of ours is told from any other */
};

extern struct nvf_state nv;

/* One call being assembled in a slot. */
struct saved {
	u32 at, size;
	u64 value;
};

struct outbuf {
	u32 off, len;
	u64 user;
};

struct call {
	int slot;
	struct nvfwd_req *req;
	u8 *data;
	u32 next;
	int nsaved, nout;
	struct saved saved[NVFWD_MAX_FIX];
	struct outbuf out[NVFWD_MAX_FIX];
	struct page **pins; /* pinned for this call's allocation, see pins_settle() */
	unsigned long npins;
};

/* slots.c */
int slot_get(void);
void slot_put(int i);
struct nvfwd_req *slot_req(int i);
void kick(int i);

/* call.c */
int place(struct call *c, u64 user, u32 len, u32 *off);
int follow(struct call *c, u32 at, u32 len, u32 *off);
int fix_fd(struct call *c, u32 at);
int pin_range(struct call *c, u32 at, u64 size);
void pins_settle(struct call *c, bool made);

/* pins.c */
void pins_keep(u64 pin, struct page **pages, unsigned long npages);
void pins_check(void);
struct call *call_new(u32 fdid, u32 cmd);
void call_free(struct call *c);

/* rm.c */
long rm_ioctl(struct nvf_file *nf, unsigned int cmd, unsigned long arg);

/* uvm.c */
long uvm_ioctl(struct nvf_file *nf, unsigned int cmd, unsigned long arg);
int uvm_process_join(struct nvf_file *nf);
void uvm_addresses_take(u64 at, u64 len);
void uvm_addresses_give(u64 at, u64 len);
void uvm_unmap(struct nvf_map *m);
void uvm_map_closed(struct vm_area_struct *vma, struct nvf_map *m);
int uvm_file_opened(struct nvf_file *nf);
void uvm_file_closed(struct nvf_file *nf);

/* show.c */
long show_ioctl(struct nvf_file *nf, unsigned int cmd, unsigned long arg);
void show_file_closed(struct nvf_file *nf);
void show_kernel_claim(void);

/* files.c */
int map_unmap(struct nvf_map *m);
extern const struct file_operations nvf_fops;
enum hrtimer_restart poll_tick(struct hrtimer *t);
irqreturn_t nvf_wake_irq(int irq, void *unused);

#endif
