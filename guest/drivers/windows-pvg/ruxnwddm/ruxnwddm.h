// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// ruxnwddm: a WDDM display miniport for the paravirtualized graphics PCI
// device. Milestone 1 is a display-only driver (the kernel-mode display-only
// model of WDDM 1.2): Windows composes the desktop in software and hands
// each changed rectangle to the driver, which copies it into the
// framebuffer the device already shows. That copy is a stepping stone,
// marked as such everywhere it happens; the full driver of the later
// milestones flips GPU-drawn surfaces instead.
//
// The device code (registers, ring, pages) is ported from ruxnpvg, which
// is a KMDF driver; here the graphics kernel owns the device and hands us
// its resources and interrupts.

#ifndef RUXNWDDM_H
#define RUXNWDDM_H

#include <ntddk.h>
#include <dispmprt.h>

#include "ruxnwddm_escape.h"

#define RUXNWDDM_DRIVER_VERSION		0x000300efu	// 0.3.239

// The device's PCI ids. The driver checks them before it maps anything.
#define RUXNWDDM_VENDOR_ID		0x106B
#define RUXNWDDM_DEVICE_ID		0xEEEE
#define RUXNWDDM_KOSM_VENDOR_ID		0x1af4
#define RUXNWDDM_KOSM_DEVICE_ID		0x10f1

// BAR 0 holds the device's 32-bit registers.
#define RUXNWDDM_REGS_LENGTH		0x4000

// The registers of BAR 0 this driver uses. Milestone 1 only reads the early
// framebuffer's bank; the ring's registers are written only after the
// RING_START escape, with the same sequence ruxnpvg uses.
#define REG_RING_ON			0x1000
#define REG_RING_BYTES			0x1004
#define REG_RING_WRITTEN		0x1008	// writing it is the kick
#define REG_RING_READ			0x100c
#define REG_RING_COMMANDS		0x1010
#define REG_DISPLAY_EVENTS		0x1014	// clears when read
#define REG_DONE			0x1018	// clears when read
#define REG_ROOT_PAGE			0x101c
#define REG_RING_WAKE			0x1020
#define REG_RING_RESUME			0x1024
#define REG_RING_RESUME_CHILD		0x1028
#define REG_FAULT			0x102c
#define REG_RING_PAGE			0x1030
#define REG_VERSION			0x1034
#define REG_RING_REFUSED		0x103c
#define REG_MODE_COUNT			0x1204
// The early framebuffer's bank, written by the firmware's pvgfb.
#define REG_EFB_PAGE			0x1210
#define REG_EFB_BYTES			0x1214
#define REG_EFB_DEPTH			0x1218
#define REG_EFB_MODE			0x121c	// height above width, 16 bits each
#define REG_CURSOR_LOOK			0x1220

// The device counts memory in 16 KiB pages.
#define RUXNWDDM_PAGE_SHIFT		14
#define RUXNWDDM_PAGE_SIZE		(1UL << RUXNWDDM_PAGE_SHIFT)

// One source, one target, one monitor.
#define RUXNWDDM_SOURCES		1
#define RUXNWDDM_CHILDREN		1
#define RUXNWDDM_SOURCE_ID		0
#define RUXNWDDM_TARGET_ID		0

// The adapter's own power state is reported for hardware id 0; the child's
// for its target id. Both happen to be 0 here, so the call says which.
#define RUXNWDDM_ADAPTER_UID		DISPLAY_ADAPTER_HW_ID

#define RUXNWDDM_BYTES_PER_PIXEL	4

// Guest GPU addresses assigned to the single VidMm aperture.
#define RUXNWDDM_APERTURE_BASE		0xC0000000ULL
#define RUXNWDDM_APERTURE_BYTES		(8ULL << 30)

// The default refresh rate when none is offered, and the dynamic cap.
#define RUXNWDDM_REFRESH_HZ		60
#define RUXNWDDM_MAX_REFRESH_HZ		240
#define RUXNWDDM_MAX_MODES		16
#define RUXNWDDM_BITS_PER_PIXEL		32

typedef struct _RUXNWDDM_MODE {
	ULONG width;
	ULONG height;
	ULONG refresh_hz;
} RUXNWDDM_MODE;

static __forceinline ULONG ruxnwddm_clamp_refresh(ULONG hz)
{
	if (!hz)
		return RUXNWDDM_REFRESH_HZ;
	return hz > RUXNWDDM_MAX_REFRESH_HZ ? RUXNWDDM_MAX_REFRESH_HZ : hz;
}

// The device asks for four MSI messages when BAR 4 is present: 0 for the
// graphics device, 1 for the mapper, 2 for Kosmodrom.
#define RUXNWDDM_MSG_GRAPHICS		0
#define RUXNWDDM_MSG_MAPPER		1
#define RUXNWDDM_MSG_KOSM		2

// A block of device memory: zeroed, contiguous, aligned to 16 KiB.
typedef struct _RUXNWDDM_PAGES {
	PVOID allocation;
	PVOID va;
	PHYSICAL_ADDRESS phys;
	SIZE_T bytes;
} RUXNWDDM_PAGES;

// A lock for code that may wait while holding it, at PASSIVE_LEVEL.
typedef struct _RUXNWDDM_LOCK {
	KEVENT event;
} RUXNWDDM_LOCK;

static __forceinline void ruxnwddm_lock_init(RUXNWDDM_LOCK *lock)
{
	KeInitializeEvent(&lock->event, SynchronizationEvent, TRUE);
}

static __forceinline void ruxnwddm_lock(RUXNWDDM_LOCK *lock)
{
	KeWaitForSingleObject(&lock->event, Executive, KernelMode, FALSE, NULL);
}

static __forceinline void ruxnwddm_unlock(RUXNWDDM_LOCK *lock)
{
	KeSetEvent(&lock->event, IO_NO_INCREMENT, FALSE);
}

#include "full.h"

// Bumped by the interrupt routine at its IRQL.
typedef struct _RUXNWDDM_IRQ_COUNTS {
	volatile LONG64 taken;
	volatile LONG64 done;
	volatile LONG64 events;
	volatile LONG64 faults;
	volatile LONG64 empty;
	volatile LONG64 other;		// message 1, the mapper's
} RUXNWDDM_IRQ_COUNTS;

#define RUXNWDDM_CHILD_MAX_ID		63
#define RUXNWDDM_CHILD_PAGES		4
#define RUXNWDDM_CHILD_BYTES		(RUXNWDDM_CHILD_PAGES * RUXNWDDM_PAGE_SIZE)
#define RUXNWDDM_CHILD_DESC_AT		0x400
#define RUXNWDDM_CHILD_DESC_BYTES	20
#define RUXNWDDM_CHILD_DEFINED		(1u << 16)
#define RUXNWDDM_CHILD_NO_FAULT		0xffffffffu
// Commands a child ring has in flight at most: a sender then waits for room,
// as for a full ring. The Linux driver allows 512.
#define RUXNWDDM_CHILD_JOBS		256
// Refused stamps a child ring remembers for waits that come later.
#define RUXNWDDM_CHILD_REFUSALS		32

// A command in a child ring until the device has stamped it, so that a
// refused place can be named by its stamp (ring_child_refusal.c).
typedef struct _RUXNWDDM_CHILD_JOB {
	ULONG64 stamp;			// 0: the slot was never used
	ULONG start;			// the ring's written counter at the command
	ULONG length;
	volatile LONG64 queued_at;	// KeQueryPerformanceCounter at the queue; 0 once its interrupt was seen
} RUXNWDDM_CHILD_JOB;

// Counters of the child rings, all of them together, for wddmtool pvg
// (ruxnwddm_escape_child_stats has the same fields in the same order). Only
// interlocked adds, so they are always on. Times are microseconds.
#define RUXNWDDM_WAKE_BUCKETS		4	// 1, 2, 3, 4 or more waiters
#define RUXNWDDM_LATENCY_BUCKETS	7	// <250 us, <500, <1 ms, <2, <4, <8, more
typedef struct _RUXNWDDM_CHILD_STATS {
	volatile LONG64 queue_calls;		// ruxnwddm_child_queue calls
	volatile LONG64 queue_stalled;		// of them, the calls that found no room at first
	volatile LONG64 space_waits;		// sleeps waiting for room, woken by completions
	volatile LONG64 space_us;		// time from the first no-room to room (or giving up)
	volatile LONG64 space_max_us;
	volatile LONG64 lock_waits;		// ring lock taken after a wait (queue, wait)
	volatile LONG64 lock_us;
	volatile LONG64 wait_calls;		// WAIT controls (pvg_task_wait)
	volatile LONG64 wait_us;
	volatile LONG64 wait_max_us;
	volatile LONG64 irq_children;		// interrupts that completed a child ring's commands
	volatile LONG64 irq_stamps;		// commands those completed
	volatile LONG64 irq_first_qpc, irq_last_qpc;	// the first and the last of them
	volatile LONG64 latency[RUXNWDDM_LATENCY_BUCKETS];	// queue to interrupt, per command
	volatile LONG64 latency_max_us;
	volatile LONG64 qpc_frequency;
	// The waiters' wakes (ring_wake.c). A completion's DPC wakes every
	// waiter of the ring: how many there were (1, 2, 3, 4 or more), and
	// wakes that found none. A waiter whose safety-net timeout ran out with
	// its condition already true missed its wake (or the interrupt came
	// late): counted with the time it slept, for a stamp and for room.
	volatile LONG64 wake_none;
	volatile LONG64 wake_waiters[RUXNWDDM_WAKE_BUCKETS];
	volatile LONG64 sleeps, wake_missed, wake_missed_us;
	volatile LONG64 space_wake_missed, space_wake_missed_us;
} RUXNWDDM_CHILD_STATS;

// A thread waiting on a child ring: its own event, on the ring's list while
// it waits, set by every wake of the ring (ring_wake.c).
typedef struct _RUXNWDDM_CHILD_WAITER {
	LIST_ENTRY link;
	KEVENT event;
} RUXNWDDM_CHILD_WAITER;

typedef struct _RUXNWDDM_CHILD_RING {
	RUXNWDDM_LOCK lock;
	// The threads waiting on the ring for a stamp or for room, each on
	// its own event (ring_wake.c). A single event set by the DPC woke
	// only one of them; the others slept to their recheck.
	KSPIN_LOCK waiters_lock;
	LIST_ENTRY waiters;
	ULONG id;
	BOOLEAN in_use;
	BOOLEAN defined;
	volatile LONG generation;
	RUXNWDDM_PAGES list_page;
	RUXNWDDM_PAGES ring_pages[RUXNWDDM_CHILD_PAGES];
	ULONG written;
	volatile LONG64 last_stamp;
	volatile LONG irq_stamp;
	volatile LONG64 completed_stamp;
	volatile LONG faulted;
	volatile LONG need_wake;

	// Under lock, see ring_child_refusal.c. The refused place the device
	// was last told to skip and its command's stamp, until it says none.
	ULONG resumed_at;
	ULONG64 resumed_stamp;
	RUXNWDDM_CHILD_JOB jobs[RUXNWDDM_CHILD_JOBS];	// by stamp % RUXNWDDM_CHILD_JOBS
	ULONG64 refusals[RUXNWDDM_CHILD_REFUSALS];	// the newest refused stamps
	ULONG64 refusal_count;
	// Stamps that may have been refused but are not known to be: from
	// a refusal at no command in flight, or one that fell out of refusals.
	ULONG64 doubt_from, doubt_to;
} RUXNWDDM_CHILD_RING;

// The first command ring, as in ruxnpvg's ring.c, plus the 63 per-task child rings.
typedef struct _RUXNWDDM_RING {
	RUXNWDDM_LOCK lock;
	BOOLEAN on;
	ULONG version;
	RUXNWDDM_PAGES root;
	RUXNWDDM_PAGES pages;
	volatile ULONG *mem;
	ULONG written;
	ULONG waited;
	ULONG rewind_at;
	ULONG last_stamp;
	volatile LONG64 sent;
	ULONG64 late;
	ULONG64 rewinds;
	volatile LONG64 refused;
	KEVENT wake;
	volatile LONG irq_stamp;
	volatile LONG faulted;
	KSPIN_LOCK child_alloc_lock;
	RUXNWDDM_CHILD_STATS stats;
	RUXNWDDM_CHILD_RING children[RUXNWDDM_CHILD_MAX_ID + 1];
} RUXNWDDM_RING;

// Where the desktop is copied to, and in what shape.
typedef struct _RUXNWDDM_SCANOUT {
	ULONG kind;			// RUXNWDDM_SCANOUT_*
	PHYSICAL_ADDRESS phys;
	SIZE_T bytes;			// mapped length
	PUCHAR va;			// mapped write-combined
	ULONG width, height, pitch;
	D3DDDIFORMAT format;
} RUXNWDDM_SCANOUT;

// What the presents have done.
typedef struct _RUXNWDDM_PRESENT_COUNTS {
	ULONG64 presents;
	ULONG64 skipped;
	ULONG64 moves;
	ULONG64 dirty_rects;
	ULONG64 bytes;
} RUXNWDDM_PRESENT_COUNTS;

struct _RUXNWDDM_ADAPTER {
	PDEVICE_OBJECT pdo;
	// The driver model this start runs: display-only (milestone 1) or
	// full render and display (milestone 2), chosen at DriverEntry.
	BOOLEAN full;
	BOOLEAN kosm_only;
	ULONGLONG link_change_id;
	ULONG link_signature;
	volatile LONG output_pq;	// active WDDM 2.2 timing, zero after adapter initialization
	DXGKRNL_INTERFACE dxgk;
	DXGK_DEVICE_INFO device_info;
	BOOLEAN started;

	// BAR 0, BAR 2, and optional BAR 4 (Kosmodrom) as assigned.
	PHYSICAL_ADDRESS regs_phys;
	ULONG regs_length;
	volatile ULONG *regs;
	PHYSICAL_ADDRESS mapper_phys;
	ULONG mapper_length;
	PHYSICAL_ADDRESS kosm_phys;
	ULONG kosm_length;
	ULONG interrupt_messages;

	// The early framebuffer's bank as read at start.
	ULONG efb_page, efb_bytes, efb_depth, efb_mode;

	// What Windows handed over at start, and its status.
	DXGK_DISPLAY_INFORMATION post;
	NTSTATUS post_status;

	RUXNWDDM_SCANOUT scanout;
	RUXNWDDM_PRESENT_COUNTS present;

	// The VidPN's modes and active state, synchronized with mode_lock.
	KSPIN_LOCK mode_lock;
	RUXNWDDM_MODE modes[RUXNWDDM_MAX_MODES];
	ULONG mode_count;
	RUXNWDDM_MODE active_mode;
	volatile LONG active_refresh_hz;
	volatile LONG hotplug_connected;
	volatile LONG modes_dirty;
	volatile LONG adopt_preferred;
	BOOLEAN source_visible;
	BOOLEAN mode_set;
	ULONG commits;
	DEVICE_POWER_STATE adapter_power;
	DEVICE_POWER_STATE monitor_power;

	RUXNWDDM_IRQ_COUNTS irq;
	RUXNWDDM_RING ring;

	// The tasks, surfaces, mapper and display of ruxnpvg (pvg.h), for the
	// full driver; allocated at add-device.
	struct _RUXNWDDM_PVG *pvg;
	struct _RUXNWDDM_KOSM *kosm;

	// The full driver's parts; unused by the display-only one.
	RUXNWDDM_FENCE fence;
	RUXNWDDM_FLIP flip;
	RUXNWDDM_VA_MAP va_map;
	RUXNWDDM_FULL_COUNTS counts;
	RUXNWDDM_BLT_DESTS blt_dests;
	RUXNWDDM_ALLOC_LIST allocs;
};

static __forceinline ULONG ruxnwddm_read(RUXNWDDM_ADAPTER *a, ULONG reg)
{
	return READ_REGISTER_ULONG((volatile ULONG *)((volatile UCHAR *)a->regs + reg));
}

static __forceinline void ruxnwddm_write(RUXNWDDM_ADAPTER *a, ULONG reg, ULONG value)
{
	WRITE_REGISTER_ULONG((volatile ULONG *)((volatile UCHAR *)a->regs + reg), value);
}

// Negotiated standalone scRGB scanout and the modes its backing can hold.
BOOLEAN kosm_hdr10_scanout(const RUXNWDDM_ADAPTER *a);
BOOLEAN kosm_fp16_scanout(const RUXNWDDM_ADAPTER *a);
BOOLEAN kosm_fp16_mode(const RUXNWDDM_ADAPTER *a, ULONG width, ULONG height);

// adapter.c: start, stop, power, adapter and child queries.
BOOLEAN ruxnwddm_show_boot_frame(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_start(RUXNWDDM_ADAPTER *a, DXGK_START_INFO *start_info,
			DXGKRNL_INTERFACE *dxgk, ULONG *views, ULONG *children);
NTSTATUS ruxnwddm_stop(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_set_power(RUXNWDDM_ADAPTER *a, ULONG uid, DEVICE_POWER_STATE state,
			    POWER_ACTION action);
NTSTATUS ruxnwddm_query_adapter_info(RUXNWDDM_ADAPTER *a, const DXGKARG_QUERYADAPTERINFO *args);
NTSTATUS ruxnwddm_query_child_relations(RUXNWDDM_ADAPTER *a, DXGK_CHILD_DESCRIPTOR *children,
					ULONG size);
NTSTATUS ruxnwddm_query_child_status(RUXNWDDM_ADAPTER *a, DXGK_CHILD_STATUS *status);
NTSTATUS ruxnwddm_release_post_display(RUXNWDDM_ADAPTER *a, D3DDDI_VIDEO_PRESENT_TARGET_ID target,
				       DXGK_DISPLAY_INFORMATION *info);

// scanout.c: finding and mapping the framebuffer the desktop is copied to.
NTSTATUS ruxnwddm_scanout_open(RUXNWDDM_ADAPTER *a);
void ruxnwddm_scanout_close(RUXNWDDM_ADAPTER *a);

// vidpn.c: one source, one target, and the host-advertised mode list.
void ruxnwddm_modes_update(RUXNWDDM_ADAPTER *a, const RUXNWDDM_MODE *modes, ULONG count);
NTSTATUS ruxnwddm_is_supported_vidpn(RUXNWDDM_ADAPTER *a, DXGKARG_ISSUPPORTEDVIDPN *args);
NTSTATUS ruxnwddm_enum_cofunc_modality(RUXNWDDM_ADAPTER *a,
				       const DXGKARG_ENUMVIDPNCOFUNCMODALITY *args);
NTSTATUS ruxnwddm_commit_vidpn(RUXNWDDM_ADAPTER *a, const DXGKARG_COMMITVIDPN *args);
NTSTATUS ruxnwddm_recommend_monitor_modes(RUXNWDDM_ADAPTER *a,
					  const DXGKARG_RECOMMENDMONITORMODES *args);

// present.c: the desktop's pixels into the scanout, by the CPU.
NTSTATUS ruxnwddm_present(RUXNWDDM_ADAPTER *a, const DXGKARG_PRESENT_DISPLAYONLY *args);
void ruxnwddm_blank(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_system_display_enable(RUXNWDDM_ADAPTER *a, UINT *width, UINT *height,
					D3DDDIFORMAT *format);
void ruxnwddm_system_display_write(RUXNWDDM_ADAPTER *a, const VOID *source, UINT width,
				   UINT height, UINT stride, UINT x, UINT y);

// interrupt.c
BOOLEAN ruxnwddm_interrupt(RUXNWDDM_ADAPTER *a, ULONG message);
void ruxnwddm_dpc(RUXNWDDM_ADAPTER *a);

// escape.c
NTSTATUS ruxnwddm_escape(RUXNWDDM_ADAPTER *a, const DXGKARG_ESCAPE *args);

// pages.c
NTSTATUS ruxnwddm_alloc_pages(RUXNWDDM_PAGES *block, SIZE_T bytes);
void ruxnwddm_free_pages(RUXNWDDM_PAGES *block);
ULONG ruxnwddm_page_number(const RUXNWDDM_PAGES *block);
NTSTATUS ruxnwddm_alloc_task_pages(RUXNWDDM_PAGES *block, SIZE_T bytes);
NTSTATUS ruxnwddm_alloc_mapper_pages(RUXNWDDM_PAGES *block, SIZE_T bytes);

// ring.c
void ruxnwddm_ring_init(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_ring_start(RUXNWDDM_ADAPTER *a);
void ruxnwddm_ring_stop(RUXNWDDM_ADAPTER *a);
void ruxnwddm_ring_free(RUXNWDDM_ADAPTER *a);
void ruxnwddm_ring_irq(RUXNWDDM_ADAPTER *a, BOOLEAN fault);
NTSTATUS ruxnwddm_ring_nop(RUXNWDDM_ADAPTER *a, BOOLEAN *late);
NTSTATUS ruxnwddm_ring_send(RUXNWDDM_ADAPTER *a, ULONG number, const ULONG *payload, ULONG words,
			    ULONG timeout_ms);

// ring_child.c
void ruxnwddm_children_init(RUXNWDDM_ADAPTER *a);
void ruxnwddm_children_stop(RUXNWDDM_ADAPTER *a);
void ruxnwddm_children_irq(RUXNWDDM_ADAPTER *a);
void ruxnwddm_children_dpc(RUXNWDDM_ADAPTER *a);
NTSTATUS ruxnwddm_child_alloc(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING **out);
void ruxnwddm_child_free(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *child);
NTSTATUS ruxnwddm_child_queue(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *child, ULONG number,
			     const ULONG *payload, ULONG words, ULONG64 *stamp_out);
LONG64 ruxnwddm_child_us_since(RUXNWDDM_CHILD_STATS *s, LONG64 start_qpc);
void ruxnwddm_child_stall_done(RUXNWDDM_ADAPTER *a, LONG64 start);
void ruxnwddm_child_completed(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *c, ULONG old, ULONG new,
			      BOOLEAN *advanced);
void ruxnwddm_child_wake_init(RUXNWDDM_CHILD_RING *child);
void ruxnwddm_child_wake_all(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *child);
void ruxnwddm_child_waiter_add(RUXNWDDM_CHILD_RING *child, RUXNWDDM_CHILD_WAITER *w);
void ruxnwddm_child_waiter_remove(RUXNWDDM_CHILD_RING *child, RUXNWDDM_CHILD_WAITER *w);
BOOLEAN ruxnwddm_child_sleep(RUXNWDDM_CHILD_WAITER *w, LONGLONG slice_100ns, LONGLONG *slept_100ns);
void ruxnwddm_child_wake_missed(RUXNWDDM_ADAPTER *a, BOOLEAN space, LONGLONG slept_100ns);
BOOLEAN ruxnwddm_child_done(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *child, LONG generation, ULONG64 stamp);
NTSTATUS ruxnwddm_child_wait_counted(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *child, LONG generation,
				     ULONG64 stamp, ULONG timeout_ms);
NTSTATUS ruxnwddm_child_wait(RUXNWDDM_ADAPTER *a, RUXNWDDM_CHILD_RING *child, LONG generation,
			    ULONG64 stamp, ULONG timeout_ms);
void ruxnwddm_child_rings_fill(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_child_rings *out);

// ring_child_refusal.c
void ruxnwddm_child_refusals_reset(RUXNWDDM_CHILD_RING *child);
void ruxnwddm_child_job_add(RUXNWDDM_CHILD_RING *child, ULONG64 stamp, ULONG start, ULONG length);
ULONG64 ruxnwddm_child_job_at(const RUXNWDDM_CHILD_RING *child, ULONG at, ULONG64 completed);
void ruxnwddm_child_refusal_note(RUXNWDDM_CHILD_RING *child, ULONG64 stamp, ULONG64 completed);
BOOLEAN ruxnwddm_child_refused(const RUXNWDDM_CHILD_RING *child, ULONG64 stamp);

// record.c
void ruxnwddm_record_mode(const RUXNWDDM_MODE *mode);
void ruxnwddm_record_ulong(PCWSTR name, ULONG value);
void ruxnwddm_record_ulong64(PCWSTR name, ULONG64 value);
ULONG ruxnwddm_record_count(PCWSTR name);
ULONG ruxnwddm_record_read(PCWSTR name);
ULONG ruxnwddm_record_read_default(PCWSTR name, ULONG fallback);
NTSTATUS ruxnwddm_note(PCWSTR name, NTSTATUS status);
NTSTATUS ruxnwddm_record_init(PUNICODE_STRING registry_path);
void ruxnwddm_record_free(void);

// blt_present.c
void ruxnwddm_blt_init(RUXNWDDM_ADAPTER *a);
void ruxnwddm_blt_note(RUXNWDDM_ADAPTER *a, const RUXNWDDM_ALLOCATION *src, const RUXNWDDM_ALLOCATION *dst,
		       const RECT *src_rect, const RECT *dst_rect);
NTSTATUS ruxnwddm_blt_dest(RUXNWDDM_ADAPTER *a, struct ruxnwddm_escape_blt_dest *q);
// klog.c: lines of processes that cannot write a log of their own.
NTSTATUS ruxnwddm_klog_line(struct ruxnwddm_escape_log *line);
NTSTATUS ruxnwddm_klog_read(struct ruxnwddm_escape_log_read *read);
void ruxnwddm_klog_event(const char *what, ULONG64 a, ULONG64 b, ULONG64 c, LONG status);

#endif
