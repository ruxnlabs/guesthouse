// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Flips of the full driver, and the vertical blank that confirms them.
//
// Windows tells the driver which allocation to show with
// SetVidPnSourceAddress and waits for a vertical-blank interrupt that names
// the address now on screen; until it comes, no queued flip completes and
// the compositor stalls. The device has no vertical blank to give, so a
// timer stands in for one at 60 Hz, as viogpu3d's flip thread does.
//
// A primary the user-mode driver made over a device surface (allocation.c)
// is shown as it is: a worker thread takes the display for the driver's own
// client the first time and then has the display show the surface with
// command 8 (pvg_display.c), once for each flip. No pixel is touched by the
// CPU on that path. The standalone standard primary instead takes a snapshot
// of the VidMm mapping before submitting the same display command.
// SetVidPnSourceAddress may come at the interrupt's level, where
// nothing can wait, so it only records the allocation; the vertical blank's
// DPC wakes the worker.
//
// STEPPING STONE, kept only as a marked fallback: a primary with no surface
// (Windows' own standard primary, or one whose surface could not be held)
// is made visible by the worker copying its pages into the early
// framebuffer, a few times a second. That is a CPU copy of the frame, and
// it is not used once the display shows surfaces. It is off unless
// Parameters\FlipCopy is 1: a primary Windows has unpinned and evicted
// keeps its old page numbers here, and mapping one of those stopped the
// guest (run rn9: 0x1A, 0x1233, a page not locked, from copy_thread).

#include "pvg_kosm.h"

// Declared in ntifs.h, which cannot be included with the display headers.
NTSYSAPI NTSTATUS NTAPI ZwWaitForSingleObject(HANDLE handle, BOOLEAN alertable, PLARGE_INTEGER timeout);

#define VSYNC_PERIOD_MS		16
#define VSYNC_CATCH_UP_100NS	10000LL		// the soonest the timer is re-armed for, 1 ms
#define COPY_EVERY_VSYNCS	4	// about 15 copies a second at most
#define TICKS_PER_MS		10000LL
enum { ADDRESS_MODE_CHANGE = 1, ADDRESS_FROM_CONTEXT = 2 };

#define RESIZE_HANDOVER_MS	4000LL
#define HOTPLUG_PULSE_MS	100LL
// What the early framebuffer is painted once the display shows surfaces: a
// colour no desktop has, so a picture from it could never pass for ours.
#define EFB_MARKER		0x00ff00ffU	// magenta, as B, G, R, A bytes

// A tick-rounded reading can add most of a clock tick to the relative
// wait for an absolute deadline. Match the timestamp in kosm_display_dpc.
static LONGLONG vsync_now_100ns(RUXNWDDM_ADAPTER *a)
{
	ULONG64 qpc;

	return (LONGLONG)(a->kosm_only ? KeQueryInterruptTimePrecise(&qpc) : KeQueryInterruptTime());
}

static LONGLONG vsync_period_100ns(RUXNWDDM_ADAPTER *a)
{
	LONG hz = InterlockedCompareExchange(&a->active_refresh_hz, 0, 0);

	if (hz <= 0 || hz > RUXNWDDM_MAX_REFRESH_HZ)
		hz = RUXNWDDM_REFRESH_HZ;
	return 10000000LL / (LONGLONG)hz;
}

// At the interrupt's level, under the graphics kernel's lock.
static BOOLEAN report_vsync(PVOID context)
{
	RUXNWDDM_ADAPTER *a = context;
	DXGKARGCB_NOTIFY_INTERRUPT_DATA note;
	DXGK_MULTIPLANE_OVERLAY_VSYNC_INFO2 plane = {0};

	RtlZeroMemory(&note, sizeof(note));
	note.InterruptType = DXGK_INTERRUPT_CRTC_VSYNC;
	note.CrtcVsync.VidPnTargetId = RUXNWDDM_TARGET_ID;
	if (InterlockedCompareExchange(&a->flip.mpo_primary, 0, 0)) {
		plane.PresentId = InterlockedCompareExchange64(&a->flip.presented_id, 0, 0);
		note.InterruptType = DXGK_INTERRUPT_CRTC_VSYNC_WITH_MULTIPLANE_OVERLAY2;
		note.CrtcVsyncWithMultiPlaneOverlay2.VidPnTargetId = RUXNWDDM_TARGET_ID;
		note.CrtcVsyncWithMultiPlaneOverlay2.PhysicalAdapterMask = 1;
		note.CrtcVsyncWithMultiPlaneOverlay2.MultiPlaneOverlayVsyncInfoCount = 1;
		note.CrtcVsyncWithMultiPlaneOverlay2.pMultiPlaneOverlayVsyncInfo = &plane;
	} else if (a->kosm_only)
		note.CrtcVsync.PhysicalAddress.QuadPart =
			InterlockedCompareExchange64(&a->flip.presented_address, 0, 0);
	else
		note.CrtcVsync.PhysicalAddress = a->flip.address;
	a->dxgk.DxgkCbNotifyInterrupt(a->dxgk.DeviceHandle, &note);
	a->dxgk.DxgkCbQueueDpc(a->dxgk.DeviceHandle);
	return TRUE;
}

static ULONG64 ms_of(RUXNWDDM_ADAPTER *a, LONGLONG ticks, ULONG per_ms)
{
	return a->flip.qpc_frequency ? (ULONG64)(ticks * per_ms / a->flip.qpc_frequency) : 0;
}

// The gap since the last vertical blank, by bucket.
static void note_vsync(RUXNWDDM_ADAPTER *a)
{
	LONGLONG now = KeQueryPerformanceCounter(NULL).QuadPart;
	ULONG64 ms;

	if (!a->flip.first_vsync) {
		a->flip.first_vsync = now;
	} else {
		ms = ms_of(a, now - a->flip.last_vsync, 1000);
		a->flip.vsync_gaps[ms < 12 ? 0 : ms < 20 ? 1 : ms < 28 ? 2 : 3]++;
	}
	a->flip.last_vsync = now;
}

// Each vertical blank, from the KTIMER's DPC or the high-resolution timer.
static void vsync_tick(RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_ALLOCATION *shown;
	BOOLEAN ignored;

	note_vsync(a);
	a->flip.vsyncs++;
	if (a->flip.vsync_enabled)
		a->dxgk.DxgkCbSynchronizeExecution(a->dxgk.DeviceHandle, report_vsync, a,
			a->kosm_only ? RUXNWDDM_MSG_KOSM : RUXNWDDM_MSG_GRAPHICS, &ignored);
	shown = a->flip.shown;
	if (!shown)
		return;
	// A new surface to show, at once; the stepping stone's copy, now and
	// then.
	if ((a->flip.shown_has_surface && (shown != a->flip.swapped ||
	     (a->kosm_only && (ULONG64)a->flip.flips != a->flip.flips_seen))) ||
	    (!a->flip.shown_has_surface && a->flip.vsyncs % COPY_EVERY_VSYNCS == 0))
		KeSetEvent(&a->flip.copy_wake, IO_NO_INCREMENT, FALSE);
}

static KDEFERRED_ROUTINE vsync_dpc;

static void vsync_dpc(PKDPC dpc, PVOID context, PVOID arg1, PVOID arg2)
{
	UNREFERENCED_PARAMETER(dpc);
	UNREFERENCED_PARAMETER(arg1);
	UNREFERENCED_PARAMETER(arg2);
	vsync_tick(context);
}

static EXT_CALLBACK vsync_high_res;

// Arms the one-shot timer for the next slot of an absolute VSync schedule at the active refresh rate.
// A periodic timer re-arms from its own late expiry, so under the
// hypervisor every lateness added up (expiries every 17.1 to 17.4 ms, about
// 52 vertical blanks a second, rn20); here a late callback only shortens
// the next gap, as viogpu3d does. A callback more than a period late gets
// one more blank about a catch-up delay later rather than losing the slot;
// more than two periods late (or shifted across a rate change) moves the schedule on.
static void vsync_arm(RUXNWDDM_ADAPTER *a)
{
	LONGLONG now = vsync_now_100ns(a);
	LONGLONG period = vsync_period_100ns(a);
	LONGLONG catch_up = min(VSYNC_CATCH_UP_100NS, period / 4);
	LONGLONG wait;

	if (InterlockedExchange(&a->flip.rate_reset, 0)) {
		a->flip.next_due = now + period;
	} else {
		LONGLONG last_done = InterlockedCompareExchange64(&a->flip.last_swap_done_it, 0, 0);

		a->flip.next_due += period;
		if (last_done > 0 && now - last_done < 10 * period) {
			LONGLONG phase = (a->flip.next_due - last_done) % period;
			LONGLONG nudge;

			if (phase < 0)
				phase += period;
			if (phase > period / 2)
				phase -= period;
			nudge = phase;
			if (nudge > period / 32)
				nudge = period / 32;
			else if (nudge < -(period / 32))
				nudge = -(period / 32);
			a->flip.next_due -= nudge;
		}
		if (a->flip.next_due + 2 * period <= now || a->flip.next_due > now + 2 * period) {
			a->flip.next_due = now + period;
			a->flip.vsyncs_resynced++;
		} else if (a->flip.next_due <= now) {
			a->flip.vsyncs_late++;
		}
	}
	wait = a->flip.next_due - now;
	if (wait < catch_up)
		wait = catch_up;
	ExSetTimer(a->flip.high_res_timer, -wait, 0, NULL);
}

void ruxnwddm_flip_rate_changed(RUXNWDDM_ADAPTER *a)
{
	InterlockedExchange(&a->flip.rate_reset, 1);
}

// A session may apply the request long after the previous display handover
// expired. Start a fresh bounded scanout hold when Windows commits its mode.
void ruxnwddm_flip_arm_resize(RUXNWDDM_ADAPTER *a)
{
	if (!a->flip.running || a->flip.stopping || !a->flip.powered)
		return;
	InterlockedExchange64(&a->flip.resize_deadline, KeQueryInterruptTime() + RESIZE_HANDOVER_MS * TICKS_PER_MS);
	KeSetEvent(&a->flip.copy_wake, IO_NO_INCREMENT, FALSE);
}

static void vsync_high_res(PEX_TIMER timer, PVOID context)
{
	RUXNWDDM_ADAPTER *a = context;

	UNREFERENCED_PARAMETER(timer);
	if (a->flip.stopping)
		return;
	vsync_tick(a);
	vsync_arm(a);
}

// Once, when the display is first taken: the early framebuffer, which the
// device no longer shows, is painted the marker colour. Not a frame path.
static void mark_efb(RUXNWDDM_ADAPTER *a)
{
	RUXNWDDM_SCANOUT *s = &a->scanout;
	SIZE_T i;

	if (!s->va || a->flip.efb_marked)
		return;
	for (i = 0; i + 4 <= (SIZE_T)s->pitch * s->height; i += 4)
		*(volatile ULONG *)(s->va + i) = EFB_MARKER;
	a->flip.efb_marked = TRUE;
}

// DWM can destroy its old primary before a new one is ready. Keep only the
// acknowledged scanout during a host resize, under the display client's lock.
void ruxnwddm_keep_resize_surface(RUXNWDDM_ADAPTER *a, struct pvg_surface *surface)
{
	if (!a->kosm_only || a->flip.stopping || a->flip.resize_surface || !surface->kosm_id ||
	    a->flip.presented_mapping != (surface->kosm_id | KOSM_SURFACE_OWN) ||
	    (LONG64)KeQueryInterruptTime() >= InterlockedCompareExchange64(&a->flip.resize_deadline, 0, 0))
		return;
	pvg_surface_hold(a->pvg, surface);
	a->flip.resize_surface = surface;
}

static void drop_resize_surface(RUXNWDDM_ADAPTER *a)
{
	if (a->flip.resize_surface) {
		pvg_surface_drop(a->pvg, a->flip.resize_surface);
		a->flip.resize_surface = NULL;
	}
}

// One standalone show is in flight at a time. Vector 2 signals shown_seq
// on both success and refusal. Only the successful reply advances the
// physical address reported to the Windows flip queue at vertical blank.
static NTSTATUS show_owned(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al)
{
	RUXNWDDM_KOSM *kosm = a->kosm;
	ULONG64 refused, seq, deadline;
	LONG64 present_id = InterlockedCompareExchange64(&al->present_id, 0, 0);
	LONG flags = InterlockedCompareExchange(&al->address_flags, 0, 0);
	LONG64 address = InterlockedCompareExchange64(&al->primary_address, 0, 0);

	NTSTATUS status;

	if (!kosm_display_all(a))
		return STATUS_DEVICE_NOT_READY;
	// During a connected resize, Windows programs the new primary before
	// DWM starts its flip queue. Complete the address latch for VidMm
	// while the host scans out the last composed image.
	if (a->flip.waiting_for_frame && a->flip.presented_mapping && flags == ADDRESS_MODE_CHANGE &&
	    (LONG64)KeQueryInterruptTime() < a->flip.resize_deadline) {
		a->flip.deferred_modeset = TRUE;
		InterlockedExchange64(&a->flip.presented_address, address);
		return STATUS_PENDING;
	}
	status = ruxnwddm_primary_snapshot(al, address);
	if (!NT_SUCCESS(status))
		return status;
	refused = *(volatile ULONG64 *)&kosm->kb->show_refused;
	if (!kosm_display_show(a, al->surface))
		return STATUS_DEVICE_DATA_ERROR;
	seq = kosm->show_seq;
	a->flip.submitted_mapping = al->surface->kosm_id | KOSM_SURFACE_OWN;
	deadline = KeQueryInterruptTime() + 1000ULL * TICKS_PER_MS;
	while (*(volatile ULONG64 *)&kosm->kb->shown_seq < seq) {
		LARGE_INTEGER timeout;
		ULONG64 now = KeQueryInterruptTime();

		if (a->flip.stopping || kosm_helper_gone(kosm))
			return STATUS_DEVICE_NOT_READY;
		if (now >= deadline)
			return STATUS_IO_TIMEOUT;
		timeout.QuadPart = -(LONGLONG)(deadline - now);
		KeWaitForSingleObject(&a->flip.show_wake, Executive, KernelMode, FALSE, &timeout);
	}
	KeMemoryBarrier();
	if (*(volatile ULONG64 *)&kosm->kb->show_refused != refused)
		return STATUS_DEVICE_DATA_ERROR;
	a->flip.deferred_modeset = FALSE;
	if ((flags & ADDRESS_FROM_CONTEXT) && al->info.width == a->flip.resize_width &&
	    al->info.height == a->flip.resize_height && (LONG)a->flip.resize_hz == a->active_refresh_hz)
		a->flip.waiting_for_frame = FALSE;
	a->flip.presented_mapping = a->flip.submitted_mapping;
	if (al->surface != a->flip.resize_surface)
		drop_resize_surface(a);
	InterlockedExchange64(&a->flip.presented_address, address);
	// A disable can complete while the old surface is waiting for its host ack.
	if (a->flip.shown == al)
		InterlockedExchange64(&a->flip.presented_id, present_id);
	if (al->surface->format == PVG_FORMAT_RGHA) {
		kosm_count_add(kosm, &kosm->counts.owned_fp16_shows, 1);
		if (al->standard_primary)
			kosm_count_add(kosm, &kosm->counts.standard_fp16_shows, 1);
	}
	if (al->standard_primary && !a->flip.standard_shows++)
		ruxnwddm_record_ulong(L"KosmStandardPrimaryWidth", al->info.width);
	return STATUS_SUCCESS;
}

// Shows the allocation's surface: the display is taken for the driver's
// client the first time, then told to show the surface. A failure is
// recorded and nothing is retried: a display command the device refused may
// have spoiled the display, and the guard's refusals are never repeated.
static BOOLEAN show_surface(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al)
{
	RUXNWDDM_CLIENT *display = a->pvg->display_client;
	NTSTATUS status = STATUS_SUCCESS;
	ULONG swap_done;

	if (a->flip.failures || !a->flip.powered)
		return FALSE;
	ruxnwddm_lock(&display->lock);
	if (!a->kosm_only && a->pvg->display->owner != display) {
		status = pvg_display_take(display);
		if (NT_SUCCESS(status))
			mark_efb(a);
	}
	if (NT_SUCCESS(status)) {
		LONGLONG start = KeQueryPerformanceCounter(NULL).QuadPart, end;
		ULONG64 us;

		if (a->kosm_only) {
			status = show_owned(a, al);
			if (status == STATUS_PENDING) {
				a->flip.swapped = al;
				ruxnwddm_unlock(&display->lock);
				return TRUE;
			}
		} else {
			kosm_display_take(a);
			if (kosm_display_show(a, al->surface))
				pvg_surface_reap(a->pvg);
			else
				status = pvg_display_swap(display, al->surface, &swap_done);
		}
		if (NT_SUCCESS(status)) {
			end = KeQueryPerformanceCounter(NULL).QuadPart;
			us = ms_of(a, end - start, 1000000);
			a->flip.swap_times[us < 2000 ? 0 : us < 4000 ? 1 : us < 8000 ? 2 : us < 16000 ? 3 : 4]++;
			if (us > a->flip.swap_most_us)
				a->flip.swap_most_us = us;
			if (!a->flip.first_swap)
				a->flip.first_swap = end;
			a->flip.last_swap = end;
		}
	}
	ruxnwddm_unlock(&display->lock);
	if (!NT_SUCCESS(status)) {
		a->flip.failures++;
		ruxnwddm_record_ulong(L"FlipShowFailed", (ULONG)status);
		return FALSE;
	}
	a->flip.swapped = al;
	a->flip.shown_count++;
	a->flip.shown_pid = al->maker_process;
	if (a->flip.shown_count == 1)
		ruxnwddm_record_ulong(L"FlipFirstShownPid", al->maker_process);
	return TRUE;
}

// STEPPING STONE: copies the primary's pages, one at a time, into the early
// framebuffer. The pages are what the last page-table update named
// (paging.c).
static void copy_primary(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al)
{
	RUXNWDDM_SCANOUT *s = &a->scanout;
	SIZE_T bytes = min((SIZE_T)al->info.size, (SIZE_T)s->pitch * s->height);
	ULONG i;

	if (!s->va || !al->pages || al->info.pitch != s->pitch)
		return;
	for (i = 0; i < al->page_count && (SIZE_T)i * PAGE_SIZE < bytes; i++) {
		PHYSICAL_ADDRESS pa;
		PVOID page;

		if (!al->pages[i])
			continue;
		pa.QuadPart = (LONGLONG)al->pages[i];
		page = MmMapIoSpaceEx(pa, PAGE_SIZE, PAGE_READONLY);
		if (!page)
			continue;
		RtlCopyMemory(s->va + (SIZE_T)i * PAGE_SIZE, page,
			      min((SIZE_T)PAGE_SIZE, bytes - (SIZE_T)i * PAGE_SIZE));
		MmUnmapIoSpace(page, PAGE_SIZE);
	}
	a->present.bytes += bytes;
	a->present.presents++;
}

// Let the interactive session apply a new host mode on the connected target.
static void notify_modes_changed(RUXNWDDM_ADAPTER *a)
{
	DXGK_CHILD_STATUS child_status;
	LARGE_INTEGER delay;
	RUXNWDDM_MODE requested;
	KIRQL irql;
	BOOLEAN mismatch;

	if (!a->started || a->flip.stopping || !a->flip.powered || !a->dxgk.DxgkCbIndicateChildStatus)
		return;
	KeAcquireSpinLock(&a->mode_lock, &irql);
	if (!a->mode_count) {
		KeReleaseSpinLock(&a->mode_lock, irql);
		return;
	}
	requested = a->modes[0];
	mismatch = !a->mode_set || RtlCompareMemory(&requested, &a->active_mode, sizeof(requested)) != sizeof(requested);
	KeReleaseSpinLock(&a->mode_lock, irql);

	if (a->kosm_only) {
		ruxnwddm_flip_arm_resize(a);
		a->flip.waiting_for_frame = mismatch;
		a->flip.resize_width = requested.width;
		a->flip.resize_height = requested.height;
		a->flip.resize_hz = requested.refresh_hz;
		InterlockedExchange(&a->flip.monitor_pending, 1);
		RtlZeroMemory(&child_status, sizeof(child_status));
		child_status.Type = StatusConnection;
		child_status.ChildUid = RUXNWDDM_TARGET_ID;
		child_status.HotPlug.Connected = TRUE;
		a->dxgk.DxgkCbIndicateChildStatus(a->dxgk.DeviceHandle, &child_status);
		ruxnwddm_record_mode(&requested);
		return;
	}
	if (!mismatch)
		return;

	ruxnwddm_klog_event(" hotplug modes w,h,hz", requested.width, requested.height, requested.refresh_hz, 0);
	RtlZeroMemory(&child_status, sizeof(child_status));
	child_status.Type = StatusConnection;
	child_status.ChildUid = RUXNWDDM_TARGET_ID;

	InterlockedExchange(&a->hotplug_connected, 0);
	child_status.HotPlug.Connected = FALSE;
	a->dxgk.DxgkCbIndicateChildStatus(a->dxgk.DeviceHandle, &child_status);

	delay.QuadPart = -HOTPLUG_PULSE_MS * TICKS_PER_MS;
	KeDelayExecutionThread(KernelMode, FALSE, &delay);
	if (a->flip.stopping || !a->started)
		return;

	InterlockedExchange(&a->hotplug_connected, 1);
	child_status.HotPlug.Connected = TRUE;
	a->dxgk.DxgkCbIndicateChildStatus(a->dxgk.DeviceHandle, &child_status);
}

static KSTART_ROUTINE copy_thread;

static void copy_thread(PVOID context)
{
	RUXNWDDM_ADAPTER *a = context;

	while (!a->flip.stopping) {
		RUXNWDDM_ALLOCATION *al;
		ULONG64 flips;
		LARGE_INTEGER wait;
		LONG64 deadline = a->flip.resize_deadline;

		if (deadline)
			wait.QuadPart = min(0LL, (LONG64)KeQueryInterruptTime() - deadline);
		KeWaitForSingleObject(&a->flip.copy_wake, Executive, KernelMode, FALSE, deadline ? &wait : NULL);
		if (a->flip.stopping)
			break;
		// Claim the shown allocation, then check it is still shown: a
		// destroy in between waits for the claim to go (flip_forget).
		flips = (ULONG64)InterlockedCompareExchange64(&a->flip.flips, 0, 0);
		al = a->flip.shown;
		InterlockedExchangePointer((PVOID volatile *)&a->flip.copying, al);
		if (al && a->flip.shown == al && flips == (ULONG64)a->flip.flips) {

			// More than one flip since the last look: the ones between
			// were replaced before they could be shown.
			if (al->surface && flips > a->flip.flips_seen + 1 && a->flip.flips_seen)
				a->flip.superseded += flips - a->flip.flips_seen - 1;
			if (al->surface && (!a->kosm_only || flips != a->flip.flips_seen ||
			    (a->flip.deferred_modeset && deadline && (LONG64)KeQueryInterruptTime() >= deadline)))
				show_surface(a, al);
			else if (a->flip.copy_allowed && !a->flip.shown_count) {
				// The stepping stone, only until surfaces are shown.
				copy_primary(a, al);
				a->flip.copied_count++;
			}
			a->flip.flips_seen = flips;
		}
		InterlockedExchangePointer((PVOID volatile *)&a->flip.copying, NULL);
		if (a->pvg) {
			if (kosm_display_all(a)) {
				kosm_display_flush_cursor(a, a->pvg);
				kosm_display_poll_modes(a);
			} else if (!a->kosm_only) {
				pvg_display_flush_cursor(a->pvg);
				if (a->pvg->display_client &&
				    InterlockedCompareExchange(&a->pvg->display->modes_waiting, 0, 0))
					pvg_display_poll_modes(a->pvg->display_client);
			}
		}
		if (InterlockedExchange(&a->modes_dirty, 0)) {
			notify_modes_changed(a);
		} else if (deadline && (LONG64)KeQueryInterruptTime() >= deadline &&
			   InterlockedCompareExchange64(&a->flip.resize_deadline, 0, deadline) == deadline) {
			a->flip.deferred_modeset = FALSE;
			ruxnwddm_lock(&a->pvg->display_client->lock);
			drop_resize_surface(a);
			ruxnwddm_unlock(&a->pvg->display_client->lock);
		}
	}
	PsTerminateSystemThread(STATUS_SUCCESS);
}

NTSTATUS ruxnwddm_flip_start(RUXNWDDM_ADAPTER *a)
{
	LARGE_INTEGER due, freq;
	NTSTATUS status;

	KeInitializeEvent(&a->flip.copy_wake, SynchronizationEvent, FALSE);
	KeInitializeEvent(&a->flip.show_wake, SynchronizationEvent, FALSE);
	a->flip.stopping = FALSE;
	a->flip.powered = TRUE;
	InterlockedExchange(&a->flip.immediate_pending, 0);
	a->flip.copy_allowed = !a->kosm_only && ruxnwddm_record_read(L"FlipCopy") == 1;
	status = PsCreateSystemThread(&a->flip.thread, SYNCHRONIZE, NULL, NULL, NULL, copy_thread, a);
	if (!NT_SUCCESS(status))
		return status;

	KeQueryPerformanceCounter(&freq);
	a->flip.qpc_frequency = freq.QuadPart;
	// A one-shot high-resolution timer on an absolute schedule (vsync_arm).
	// Only if none can be had, a KTIMER of 16 ms, which fires on the system
	// clock's ticks (15.6 ms unless something asks for finer), so its gaps
	// go 15.6 and 31.2 ms.
	a->flip.vsyncs_late = 0;
	a->flip.vsyncs_resynced = 0;
	a->flip.high_res_timer = ExAllocateTimer(vsync_high_res, a, EX_TIMER_HIGH_RESOLUTION);
	if (a->flip.high_res_timer) {
		a->flip.next_due = vsync_now_100ns(a);
		vsync_arm(a);
	} else {
		KeInitializeDpc(&a->flip.dpc, vsync_dpc, a);
		KeInitializeTimerEx(&a->flip.timer, NotificationTimer);
		due.QuadPart = -VSYNC_PERIOD_MS * TICKS_PER_MS;
		KeSetTimerEx(&a->flip.timer, due, VSYNC_PERIOD_MS, &a->flip.dpc);
	}
	a->flip.running = TRUE;
	return STATUS_SUCCESS;
}

void ruxnwddm_flip_stop(RUXNWDDM_ADAPTER *a)
{
	if (!a->flip.running)
		return;
	// First, so that the one-shot timer's callback re-arms no more.
	a->flip.stopping = TRUE;
	KeSetEvent(&a->flip.show_wake, IO_NO_INCREMENT, FALSE);
	if (a->flip.high_res_timer) {
		ExDeleteTimer(a->flip.high_res_timer, TRUE, TRUE, NULL);
		a->flip.high_res_timer = NULL;
	} else {
		KeCancelTimer(&a->flip.timer);
	}
	KeFlushQueuedDpcs();
	KeSetEvent(&a->flip.copy_wake, IO_NO_INCREMENT, FALSE);
	if (a->flip.thread) {
		ZwWaitForSingleObject(a->flip.thread, FALSE, NULL);
		ZwClose(a->flip.thread);
		a->flip.thread = NULL;
	}
	if (a->kosm_only && a->kosm) {
		// If power-down raced the last K_SHOW, either its predecessor or
		// the submitted frame may still own the export. Forget both.
		struct kosm_k_unshow rec = { 0 };
		ULONG ids[] = { a->flip.presented_mapping, a->flip.submitted_mapping };

		rec.hdr = KOSM_HDR(KOSM_OP_K_UNSHOW, KOSM_WORDS(rec), 0);
		for (ULONG i = 0; i < RTL_NUMBER_OF(ids); i++) {
			if (ids[i] && (i == 0 || ids[i] != ids[0])) {
				rec.mapping_id = ids[i];
				(void)kosm_kring_put(a->kosm, &rec, sizeof(rec));
			}
		}
		a->flip.waiting_for_frame = FALSE;
		a->flip.deferred_modeset = FALSE;
		InterlockedExchange64(&a->flip.resize_deadline, 0);
		ruxnwddm_lock(&a->pvg->display_client->lock);
		drop_resize_surface(a);
		ruxnwddm_unlock(&a->pvg->display_client->lock);
		a->flip.submitted_mapping = a->flip.presented_mapping = 0;
		a->flip.presented_address = 0;
		a->flip.mpo_primary = FALSE;
		a->flip.presented_id = 0;
		a->flip.shown = a->flip.swapped = NULL;
	}
	a->flip.running = FALSE;
}

// DXGI surface formats the display scans out directly: BGRA8/BGRX8 (4 BPP)
// and IEEE half-float RGBA16F ("RGhA", 8 BPP).
static BOOLEAN is_displayable(RUXNWDDM_ADAPTER *a, unsigned int format)
{
	return ((format == 23 || format == 24) && kosm_hdr10_scanout(a)) || format == 87 || format == 88 || format == 90 || format == 91 ||
	       format == 92 || format == 93 ||	// B8G8R8A8/X8, typeless, sRGB
	       format == 9 || format == 10;					// R16G16B16A16 typeless, float
}

// May come at the interrupt's level for a flip: no lock, no waiting, no
// paging; the two fields are written with single stores.
static NTSTATUS set_primary(RUXNWDDM_ADAPTER *a, const DXGKARG_SETVIDPNSOURCEADDRESS *args,
	BOOLEAN mpo, ULONGLONG present_id)
{
	RUXNWDDM_ALLOCATION *al = args->hAllocation;

	if (args->VidPnSourceId != RUXNWDDM_SOURCE_ID)
		return STATUS_INVALID_PARAMETER;
	if (a->kosm_only && al) {
		if (!al->surface || (!al->standard_primary && !is_displayable(a, al->info.format)))
			return STATUS_NOT_SUPPORTED;
		if (al->surface->format == PVG_FORMAT_RGHA) {
			if (!kosm_fp16_mode(a, al->info.width, al->info.height))
				return STATUS_NOT_SUPPORTED;
		} else if (al->surface->format == PVG_FORMAT_RGB10 || al->surface->format == PVG_FORMAT_BGR10) {
			if (!kosm_hdr10_scanout(a) || (al->info.format != 24 && al->info.format != 23))
				return STATUS_NOT_SUPPORTED;
		} else if (al->surface->format != PVG_FORMAT_BGRA || al->info.format == 24 || al->info.format == 23)
			return STATUS_NOT_SUPPORTED;
		InterlockedExchange(&al->address_flags, (args->Flags.ModeChange ? ADDRESS_MODE_CHANGE : 0) |
				    (args->ContextCount ? ADDRESS_FROM_CONTEXT : 0));
		InterlockedExchange64(&al->primary_address, args->PrimaryAddress.QuadPart);
		InterlockedExchange64(&al->present_id, present_id);
	}
	a->flip.address = args->PrimaryAddress;
	// Read here, while the allocation is surely alive, so that the DPC
	// never needs to look inside one that may be going.
	a->flip.shown_has_surface = al && al->surface && (al->standard_primary || is_displayable(a, al->info.format));
	InterlockedExchangePointer((PVOID volatile *)&a->flip.shown, al);
	if (mpo && !al)
		InterlockedExchange64(&a->flip.presented_id, present_id);
	InterlockedExchange(&a->flip.mpo_primary, mpo);
	InterlockedIncrement64(&a->flip.flips);
	if (a->flip.shown_has_surface) {
		if (KeGetCurrentIrql() <= DISPATCH_LEVEL) {
			KeSetEvent(&a->flip.copy_wake, IO_NO_INCREMENT, FALSE);
		} else {
			InterlockedExchange(&a->flip.immediate_pending, 1);
			a->dxgk.DxgkCbQueueDpc(a->dxgk.DeviceHandle);
		}
	}
	return STATUS_SUCCESS;
}

NTSTATUS ruxnwddm_set_source_address(RUXNWDDM_ADAPTER *a, const DXGKARG_SETVIDPNSOURCEADDRESS *args)
{
	return set_primary(a, args, FALSE, 0);
}

static BOOLEAN primary_plane_geometry(RUXNWDDM_ALLOCATION *al, const DXGK_MULTIPLANE_OVERLAY_ATTRIBUTES3 *attr)
{
	const RECT full = { 0, 0, (LONG)al->info.width, (LONG)al->info.height };
	return !attr->Flags.Value && !attr->Blend.Value && attr->Rotation <= D3DDDI_ROTATION_IDENTITY &&
	       RtlCompareMemory(&attr->SrcRect, &full, sizeof(full)) == sizeof(full) &&
	       RtlCompareMemory(&attr->DstRect, &full, sizeof(full)) == sizeof(full) &&
	       RtlCompareMemory(&attr->ClipRect, &full, sizeof(full)) == sizeof(full);
}

NTSTATUS ruxnwddm_check_primary_plane(const HANDLE adapter, DXGKARG_CHECKMULTIPLANEOVERLAYSUPPORT3 *args)
{
	RUXNWDDM_ADAPTER *a = adapter;
	DXGK_MULTIPLANE_OVERLAY_PLANE_WITH_SOURCE2 *plane;
	RUXNWDDM_ALLOCATION *al;

	args->ReturnInfo.Value = 0;
	args->Supported = FALSE;
	if (!kosm_hdr10_scanout(a) || args->PostCompositionCount || args->PlaneCount != 1 || !args->ppPlanes)
		return STATUS_SUCCESS;
	plane = args->ppPlanes[0];
	if (!plane || plane->LayerIndex || plane->VidPnSourceId != RUXNWDDM_SOURCE_ID)
		return STATUS_SUCCESS;
	al = plane->hAllocation;
	if (!al || !al->surface || !primary_plane_geometry(al, &plane->PlaneAttributes))
		return STATUS_SUCCESS;
	if (al->surface->format == PVG_FORMAT_RGHA)
		args->Supported = plane->PlaneAttributes.ColorSpaceType == D3DDDI_COLOR_SPACE_RGB_FULL_G10_NONE_P709;
	else if (al->surface->format == PVG_FORMAT_RGB10 || al->surface->format == PVG_FORMAT_BGR10)
		args->Supported = a->output_pq && plane->PlaneAttributes.ColorSpaceType == D3DDDI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
	else if (al->surface->format == PVG_FORMAT_BGRA)
		args->Supported = !a->output_pq && plane->PlaneAttributes.ColorSpaceType == D3DDDI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
	return STATUS_SUCCESS;
}

// A single unscaled desktop plane. The adapter has no overlay compositor.
NTSTATUS ruxnwddm_set_mpo_primary(const HANDLE adapter, DXGKARG_SETVIDPNSOURCEADDRESSWITHMULTIPLANEOVERLAY3 *args)
{
	DXGKARG_SETVIDPNSOURCEADDRESS flip = {0};
	DXGK_MULTIPLANE_OVERLAY_PLANE3 *plane;
	ULONGLONG present_id = 0;

	args->OutputFlags.Value = 0;
	flip.VidPnSourceId = args->VidPnSourceId;
	if (args->PlaneCount > 1 || args->pPostComposition)
		return STATUS_NOT_SUPPORTED;
	if (args->PlaneCount) {
		if (!args->ppPlanes || !(plane = args->ppPlanes[0]) || plane->LayerIndex)
			return STATUS_INVALID_PARAMETER;
		plane->OutputFlags.Value = 0;
		present_id = plane->PresentId;
		if (plane->InputFlags.Enabled) {
			DXGK_PRIMARYCONTEXTDATA *data;
			if (plane->ContextCount != 1 || !plane->ppContextData ||
			    !(data = plane->ppContextData[0]) || !data->hAllocation)
				return STATUS_INVALID_PARAMETER;
			if (plane->PlaneAttributes.Flags.Value || plane->PlaneAttributes.Blend.Value ||
			    plane->PlaneAttributes.Rotation > D3DDDI_ROTATION_IDENTITY ||
			    RtlCompareMemory(&plane->PlaneAttributes.SrcRect, &plane->PlaneAttributes.DstRect,
			                     sizeof(RECT)) != sizeof(RECT))
				return STATUS_NOT_SUPPORTED;
			flip.ContextCount = plane->ContextCount;
			flip.hAllocation = data->hAllocation;
			flip.PrimarySegment = data->SegmentId;
			flip.PrimaryAddress = data->SegmentAddress;
		}
	}
	return set_primary(adapter, &flip, TRUE, present_id);
}

// An allocation about to be freed must not be copied from any more.
void ruxnwddm_flip_forget(RUXNWDDM_ADAPTER *a, RUXNWDDM_ALLOCATION *al)
{
	LARGE_INTEGER wait;

	if (!a->flip.running)
		return;
	InterlockedCompareExchangePointer((PVOID volatile *)&a->flip.shown, NULL, al);
	wait.QuadPart = -TICKS_PER_MS;
	while (a->flip.copying == al)
		KeDelayExecutionThread(KernelMode, FALSE, &wait);
}

NTSTATUS ruxnwddm_control_interrupt(RUXNWDDM_ADAPTER *a, DXGK_INTERRUPT_TYPE type, BOOLEAN enable)
{
	// Only the vertical blank is ours to give; other kinds are accepted and
	// never raised.
	if (type == DXGK_INTERRUPT_CRTC_VSYNC || type == DXGK_INTERRUPT_CRTC_VSYNC_WITH_MULTIPLANE_OVERLAY2)
		a->flip.vsync_enabled = enable;
	return STATUS_SUCCESS;
}

NTSTATUS ruxnwddm_get_scan_line(RUXNWDDM_ADAPTER *a, DXGKARG_GETSCANLINE *args)
{
	LONGLONG now = vsync_now_100ns(a);
	LONGLONG period = vsync_period_100ns(a);
	LONGLONG due = a->flip.next_due;
	LONGLONG elapsed, active;
	ULONG height;
	KIRQL irql;

	KeAcquireSpinLock(&a->mode_lock, &irql);
	height = a->mode_set && a->active_mode.height ? a->active_mode.height : a->scanout.height;
	KeReleaseSpinLock(&a->mode_lock, irql);
	if (!height)
		height = 720;

	if (!a->flip.running || period <= 0) {
		args->InVerticalBlank = FALSE;
		args->ScanLine = 0;
		return STATUS_SUCCESS;
	}
	elapsed = period - (due - now);
	while (elapsed < 0)
		elapsed += period;
	elapsed %= period;
	active = period - period / 20;
	if (elapsed >= active) {
		args->InVerticalBlank = TRUE;
		args->ScanLine = 0;
	} else {
		args->InVerticalBlank = FALSE;
		args->ScanLine = (UINT)((elapsed * (LONGLONG)height) / active);
		if (args->ScanLine >= height)
			args->ScanLine = height - 1;
	}
	return STATUS_SUCCESS;
}

// The adapter's power, as the graphics kernel sets it. Off, nothing is
// shown (run rn24b: a take tried while the device was off counted as a
// failure, and the gate that stops showing after one kept the screen black
// after the resume). Back on, it may be a new device, with nothing taken
// and nothing shown: the failures of the device before are recorded and
// the gate opens again. That is not a refused command sent again: the
// device that refused, if any, is gone.
void ruxnwddm_flip_power(RUXNWDDM_ADAPTER *a, BOOLEAN on)
{
	if (!on) {
		a->flip.powered = FALSE;
		return;
	}
	if (a->flip.failures) {
		ruxnwddm_record_ulong64(L"FlipFailuresBeforePowerUp", a->flip.failures);
		a->flip.failures_before_power_up += a->flip.failures;
	}
	a->flip.failures = 0;
	a->flip.swapped = NULL;
	a->flip.powered = TRUE;
}
