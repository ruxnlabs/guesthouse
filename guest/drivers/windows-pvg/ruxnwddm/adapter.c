// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// The adapter: start and stop, power, and what it tells Windows about
// itself and its one monitor. At start it checks the PCI ids, finds BAR 0,
// BAR 2 and the interrupt among the resources, maps BAR 0 and reads the
// early framebuffer's bank, takes over the display from the driver before
// it (or from the firmware) and opens the framebuffer the desktop will be
// copied to. Standalone reads its firmware bank and negotiates the helper
// on BAR 4. A missing helper or display capability fails its start.
//
// The order of steps and the handling of the POST display follow viogpudo
// in utmapp/viogpu-wddm (BSD-3-Clause, Copyright (C) 2019-2022 Red Hat,
// Inc.); the code is ours.

#include "pvg_kosm.h"

// QEMU patch 0015. These 32-bit registers are in the second page of BAR 4.
#define KOSM_FB_ON      (KOSM_BAR_PAGE + 0x100u)
#define KOSM_FB_COUNT   (KOSM_BAR_PAGE + 0x104u)
#define KOSM_FB_SELECT  (KOSM_BAR_PAGE + 0x108u)
#define KOSM_FB_SIZE    (KOSM_BAR_PAGE + 0x10cu)
#define KOSM_FB_PAGE    (KOSM_BAR_PAGE + 0x110u)
#define KOSM_FB_LENGTH  (KOSM_BAR_PAGE + 0x114u)
#define KOSM_FB_DEPTH   (KOSM_BAR_PAGE + 0x118u)
#define KOSM_FB_MODE    (KOSM_BAR_PAGE + 0x11cu)

// The PCI header's first bytes: vendor and device ids.
typedef struct _PCI_IDS {
	USHORT vendor;
	USHORT device;
} PCI_IDS;

static NTSTATUS check_ids(RUXNWDDM_ADAPTER *a)
{
	PCI_IDS ids = { 0 };
	ULONG read = 0;
	NTSTATUS status;

	status = a->dxgk.DxgkCbReadDeviceSpace(a->dxgk.DeviceHandle, DXGK_WHICHSPACE_CONFIG,
					       &ids, 0, sizeof(ids), &read);
	if (!NT_SUCCESS(status))
		return status;
	ruxnwddm_record_ulong(L"PciIds", ((ULONG)ids.device << 16) | ids.vendor);
	if (read != sizeof(ids))
		return STATUS_GRAPHICS_DRIVER_MISMATCH;
	a->kosm_only = ids.vendor == RUXNWDDM_KOSM_VENDOR_ID && ids.device == RUXNWDDM_KOSM_DEVICE_ID;
	if (a->kosm_only)
		return a->full ? STATUS_SUCCESS : STATUS_GRAPHICS_DRIVER_MISMATCH;
	if (ids.vendor != RUXNWDDM_VENDOR_ID || ids.device != RUXNWDDM_DEVICE_ID)
		return STATUS_GRAPHICS_DRIVER_MISMATCH;
	return STATUS_SUCCESS;
}

// Translated PCI memory descriptors follow the implemented BARs in order.
// An MSI capability is represented by one interrupt descriptor.
static void find_resources(RUXNWDDM_ADAPTER *a)
{
	PCM_RESOURCE_LIST list = a->device_info.TranslatedResourceList;
	PCM_PARTIAL_RESOURCE_LIST partial;
	ULONG memory_seen = 0;
	ULONG i;

	a->regs_phys.QuadPart = a->mapper_phys.QuadPart = a->kosm_phys.QuadPart = 0;
	a->regs_length = a->mapper_length = a->kosm_length = a->interrupt_messages = 0;
	if (!list || list->Count == 0)
		return;
	partial = &list->List[0].PartialResourceList;
	for (i = 0; i < partial->Count; i++) {
		PCM_PARTIAL_RESOURCE_DESCRIPTOR d = &partial->PartialDescriptors[i];

		switch (d->Type) {
		case CmResourceTypeMemory:
			if (a->kosm_only) {
				// BARs are in PCI order. On 1af4:10f1 only BAR 4
				// is implemented. An expansion ROM may follow it.
				if (memory_seen == 0) {
					a->kosm_phys = d->u.Memory.Start;
					a->kosm_length = d->u.Memory.Length;
				}
			} else if (memory_seen == 0) {
				a->regs_phys = d->u.Memory.Start;
				a->regs_length = d->u.Memory.Length;
			} else if (memory_seen == 1) {
				a->mapper_phys = d->u.Memory.Start;
				a->mapper_length = d->u.Memory.Length;
			} else if (memory_seen == 2) {
				a->kosm_phys = d->u.Memory.Start;
				a->kosm_length = d->u.Memory.Length;
			}
			memory_seen++;
			break;
		case CmResourceTypeInterrupt:
			if (d->Flags & CM_RESOURCE_INTERRUPT_MESSAGE)
				a->interrupt_messages++;
			break;
		default:
			break;
		}
	}
	ruxnwddm_record_ulong(L"MemoryResources", memory_seen);
	ruxnwddm_record_ulong(L"InterruptMessages", a->interrupt_messages);
	ruxnwddm_record_ulong64(L"Bar0Address", (ULONG64)a->regs_phys.QuadPart);
	ruxnwddm_record_ulong(L"Bar0Length", a->regs_length);
	ruxnwddm_record_ulong64(L"Bar2Address", (ULONG64)a->mapper_phys.QuadPart);
	ruxnwddm_record_ulong(L"Bar2Length", a->mapper_length);
	ruxnwddm_record_ulong64(L"Bar4Address", (ULONG64)a->kosm_phys.QuadPart);
	ruxnwddm_record_ulong(L"Bar4Length", a->kosm_length);
}

// Reads the bank pvgfb wrote: reads only, the same ones ruxnpvg's display
// makes before it takes the screen.
static void read_efb_bank(RUXNWDDM_ADAPTER *a)
{
	a->efb_page = ruxnwddm_read(a, REG_EFB_PAGE);
	a->efb_bytes = ruxnwddm_read(a, REG_EFB_BYTES);
	a->efb_depth = ruxnwddm_read(a, REG_EFB_DEPTH);
	a->efb_mode = ruxnwddm_read(a, REG_EFB_MODE);
	ruxnwddm_record_ulong(L"EfbPage", a->efb_page);
	ruxnwddm_record_ulong(L"EfbBytes", a->efb_bytes);
	ruxnwddm_record_ulong(L"EfbDepth", a->efb_depth);
	ruxnwddm_record_ulong(L"EfbMode", a->efb_mode);
	ruxnwddm_record_ulong(L"ModeCount", ruxnwddm_read(a, REG_MODE_COUNT));
}

// The ROM writes FB_MODE to show the image. Only FB_SIZE can be read
// back. Firmware may have left the selector at the end of enumeration.
static NTSTATUS read_kosm_bank(RUXNWDDM_ADAPTER *a)
{
	volatile UCHAR *bar = a->kosm->bar;

	if (!KOSM_MMIO_READ32(bar, KOSM_FB_ON) || KOSM_MMIO_READ32(bar, KOSM_FB_COUNT) != 1)
		return STATUS_GRAPHICS_NO_DISPLAY_MODE_MANAGEMENT_SUPPORT;
	KOSM_MMIO_WRITE32(bar, KOSM_FB_SELECT, 0);
	a->efb_mode = KOSM_MMIO_READ32(bar, KOSM_FB_SIZE);
	a->efb_page = KOSM_MMIO_READ32(bar, KOSM_FB_PAGE);
	a->efb_bytes = KOSM_MMIO_READ32(bar, KOSM_FB_LENGTH);
	a->efb_depth = KOSM_MMIO_READ32(bar, KOSM_FB_DEPTH);
	return a->efb_mode != MAXULONG ? STATUS_SUCCESS : STATUS_DEVICE_CONFIGURATION_ERROR;
}

// A PCI reset clears the ROM's registers. The reserved framebuffer still
// belongs to the POST display Windows handed over when the adapter started.
static NTSTATUS restore_kosm_bank(RUXNWDDM_ADAPTER *a)
{
	volatile UCHAR *bar = a->kosm->bar;

	KOSM_MMIO_WRITE32(bar, KOSM_FB_ON, 1);
	KOSM_MMIO_WRITE32(bar, KOSM_FB_SELECT, 0);
	if (KOSM_MMIO_READ32(bar, KOSM_FB_SIZE) != a->efb_mode)
		return STATUS_DEVICE_CONFIGURATION_ERROR;
	KOSM_MMIO_WRITE32(bar, KOSM_FB_PAGE, a->efb_page);
	KOSM_MMIO_WRITE32(bar, KOSM_FB_LENGTH, a->efb_bytes);
	KOSM_MMIO_WRITE32(bar, KOSM_FB_DEPTH, a->efb_depth);
	KOSM_MMIO_WRITE32(bar, KOSM_FB_MODE, a->efb_mode);
	return STATUS_SUCCESS;
}

// SystemDisplayEnable runs with other processors frozen. FB_MODE is a
// single MMIO store and needs neither a Kosm ring slot nor an interrupt.
BOOLEAN ruxnwddm_show_boot_frame(RUXNWDDM_ADAPTER *a)
{
	if (!a->kosm || !a->kosm->bar)
		return FALSE;
	KOSM_MMIO_WRITE32(a->kosm->bar, KOSM_FB_MODE, a->efb_mode);
	return TRUE;
}

static BOOLEAN kosm_vector_connected(PVOID context)
{
	UNREFERENCED_PARAMETER(context);
	return TRUE;
}

static NTSTATUS start_kosm_transport(RUXNWDDM_ADAPTER *a)
{
	BOOLEAN connected = FALSE;
	NTSTATUS status;

	if (a->kosm_only) {
		// PCI MSI allocates a single translated resource for all messages.
		// Check the assigned message 2 through the port's interrupt table.
		if (!a->interrupt_messages || a->kosm_length != KOSM_BAR_BYTES)
			return STATUS_DEVICE_CONFIGURATION_ERROR;
		status = a->dxgk.DxgkCbSynchronizeExecution(a->dxgk.DeviceHandle,
				kosm_vector_connected, a, RUXNWDDM_MSG_KOSM, &connected);
		if (!NT_SUCCESS(status) || !connected)
			return STATUS_DEVICE_CONFIGURATION_ERROR;
	}
	status = kosm_start(a);
	if (!a->kosm_only)
		return STATUS_SUCCESS;
	if (!NT_SUCCESS(status))
		return status;
	if (!a->kosm || !a->kosm->surfaces_enabled)
		return STATUS_DEVICE_CONFIGURATION_ERROR;
	return STATUS_SUCCESS;
}

static void take_post_display(RUXNWDDM_ADAPTER *a)
{
	RtlZeroMemory(&a->post, sizeof(a->post));
	a->post.TargetId = D3DDDI_ID_UNINITIALIZED;
	a->post_status = STATUS_NOT_SUPPORTED;
	if (a->dxgk.DxgkCbAcquirePostDisplayOwnership)
		a->post_status = a->dxgk.DxgkCbAcquirePostDisplayOwnership(a->dxgk.DeviceHandle,
									   &a->post);
	ruxnwddm_record_ulong(L"PostStatus", (ULONG)a->post_status);
	ruxnwddm_record_ulong(L"PostWidth", a->post.Width);
	ruxnwddm_record_ulong(L"PostHeight", a->post.Height);
	ruxnwddm_record_ulong(L"PostPitch", a->post.Pitch);
	ruxnwddm_record_ulong(L"PostFormat", (ULONG)a->post.ColorFormat);
	ruxnwddm_record_ulong64(L"PostAddress", (ULONG64)a->post.PhysicAddress.QuadPart);
}

static void unmap_regs(RUXNWDDM_ADAPTER *a)
{
	if (a->regs) {
		MmUnmapIoSpace((PVOID)a->regs, a->regs_length);
		a->regs = NULL;
	}
}

NTSTATUS ruxnwddm_start(RUXNWDDM_ADAPTER *a, DXGK_START_INFO *start_info,
			DXGKRNL_INTERFACE *dxgk, ULONG *views, ULONG *children)
{
	NTSTATUS status;

	UNREFERENCED_PARAMETER(start_info);

	ruxnwddm_record_count(L"StartCount");
	// Keep no more of the interface than this driver was built against.
	RtlCopyMemory(&a->dxgk, dxgk, min(dxgk->Size, sizeof(a->dxgk)));

	status = a->dxgk.DxgkCbGetDeviceInformation(a->dxgk.DeviceHandle, &a->device_info);
	if (NT_SUCCESS(status))
		status = check_ids(a);
	if (!NT_SUCCESS(status))
		goto fail;

	find_resources(a);
	if (a->kosm_only) {
		status = start_kosm_transport(a);
		if (NT_SUCCESS(status))
			status = read_kosm_bank(a);
		if (!NT_SUCCESS(status))
			goto fail;
	} else {
		if (a->regs_length != RUXNWDDM_REGS_LENGTH) {
			status = STATUS_DEVICE_CONFIGURATION_ERROR;
			goto fail;
		}
		a->regs = MmMapIoSpaceEx(a->regs_phys, a->regs_length, PAGE_READWRITE | PAGE_NOCACHE);
		if (!a->regs) {
			status = STATUS_INSUFFICIENT_RESOURCES;
			goto fail;
		}
		read_efb_bank(a);
	}
	take_post_display(a);

	status = ruxnwddm_scanout_open(a);
	if (!NT_SUCCESS(status))
		goto fail;
	a->modes[0].width = a->scanout.width;
	a->modes[0].height = a->scanout.height;
	a->modes[0].refresh_hz = RUXNWDDM_REFRESH_HZ;
	a->mode_count = 1;
	a->active_mode = a->modes[0];
	InterlockedExchange(&a->active_refresh_hz, RUXNWDDM_REFRESH_HZ);
	InterlockedExchange(&a->hotplug_connected, 1);
	InterlockedExchange(&a->modes_dirty, 0);
	InterlockedExchange(&a->adopt_preferred, 0);
	if (a->full) {
		KeInitializeSpinLock(&a->va_map.lock);
		ruxnwddm_fence_init(a);
		status = pvg_start(a->pvg);
		if (!NT_SUCCESS(status))
			goto fail;
		if (a->kosm_only) {
			kosm_display_take(a);
			if (!kosm_display_all(a)) {
				status = STATUS_DEVICE_NOT_READY;
				goto fail;
			}
		} else {
			(void)start_kosm_transport(a);
		}
		status = ruxnwddm_flip_start(a);
		if (!NT_SUCCESS(status))
			goto fail;
	}

	*views = RUXNWDDM_SOURCES;
	*children = RUXNWDDM_CHILDREN;
	a->started = TRUE;
	if (a->kosm_only)
		KeSetEvent(&a->flip.copy_wake, IO_NO_INCREMENT, FALSE);
	ruxnwddm_record_ulong(L"StartStatus", 0);
	return STATUS_SUCCESS;

fail:
	if (a->full) {
		ruxnwddm_flip_stop(a);
		kosm_stop(a);
		if (a->pvg->task_gate)
			pvg_power_down(a->pvg);
		pvg_stop(a->pvg);
	}
	ruxnwddm_scanout_close(a);
	ruxnwddm_record_ulong(L"StartStatus", (ULONG)status);
	unmap_regs(a);
	return status;
}

NTSTATUS ruxnwddm_stop(RUXNWDDM_ADAPTER *a)
{
	a->started = FALSE;
	InterlockedExchange(&a->hotplug_connected, 0);
	if (a->full) {
		ruxnwddm_flip_stop(a);
		kosm_stop(a);
		// The screen and the tasks go while the ring still runs.
		pvg_power_down(a->pvg);
	}
	ruxnwddm_ring_stop(a);
	if (a->full)
		pvg_stop(a->pvg);
	ruxnwddm_scanout_close(a);
	unmap_regs(a);
	ruxnwddm_record_count(L"StopCount");
	return STATUS_SUCCESS;
}

// Hands the display back, for the driver that comes next (the basic display
// driver, or this one again after an update), in the shape it is in now.
NTSTATUS ruxnwddm_release_post_display(RUXNWDDM_ADAPTER *a, D3DDDI_VIDEO_PRESENT_TARGET_ID target,
				       DXGK_DISPLAY_INFORMATION *info)
{
	RtlZeroMemory(info, sizeof(*info));
	info->Width = a->scanout.width;
	info->Height = a->scanout.height;
	info->Pitch = a->scanout.pitch;
	info->ColorFormat = a->scanout.format;
	info->PhysicAddress = a->scanout.phys;
	info->TargetId = target;
	info->AcpiId = a->post.AcpiId;
	ruxnwddm_record_count(L"ReleasePostCount");
	return ruxnwddm_stop(a);
}

NTSTATUS ruxnwddm_set_power(RUXNWDDM_ADAPTER *a, ULONG uid, DEVICE_POWER_STATE state,
			    POWER_ACTION action)
{
	UNREFERENCED_PARAMETER(action);

	if (uid != RUXNWDDM_ADAPTER_UID) {
		// The monitor: off means the desktop need not be copied.
		a->monitor_power = state;
		return STATUS_SUCCESS;
	}
	if (a->kosm_only && a->adapter_power == state)
		return STATUS_SUCCESS;
	if (state != PowerDeviceD0) {
		// The screen and the tasks go first, while the ring still
		// runs; then the ring goes off before the device sleeps.
		if (a->full) {
			ruxnwddm_flip_power(a, FALSE);
			if (a->kosm_only)
				ruxnwddm_flip_stop(a);
			kosm_stop(a);
			pvg_power_down(a->pvg);
		}
		ruxnwddm_ring_stop(a);
	} else if (a->full && a->started) {
		NTSTATUS status = start_kosm_transport(a);

		if (NT_SUCCESS(status) && a->kosm_only)
			status = restore_kosm_bank(a);
		if (NT_SUCCESS(status) && a->kosm_only) {
			kosm_display_take(a);
			status = kosm_display_all(a) ? ruxnwddm_flip_start(a) : STATUS_DEVICE_NOT_READY;
		}
		if (!NT_SUCCESS(status)) {
			kosm_stop(a);
			return status;
		}
		pvg_power_up(a->pvg);
		ruxnwddm_flip_power(a, TRUE);
		if (a->kosm_only)
			KeSetEvent(&a->flip.copy_wake, IO_NO_INCREMENT, FALSE);
	}
	a->adapter_power = state;
	ruxnwddm_record_ulong(L"AdapterPower", (ULONG)state);
	return STATUS_SUCCESS;
}

NTSTATUS ruxnwddm_query_adapter_info(RUXNWDDM_ADAPTER *a, const DXGKARG_QUERYADAPTERINFO *args)
{
	DXGK_DRIVERCAPS *caps;

	UNREFERENCED_PARAMETER(a);

	ruxnwddm_record_ulong(L"LastQueryType", (ULONG)args->Type);
	ruxnwddm_record_ulong(L"LastQuerySize", args->OutputDataSize);
	if (args->Type != DXGKQAITYPE_DRIVERCAPS)
		return STATUS_NOT_SUPPORTED;
	// Windows passes the caps of the interface version the driver claims
	// (WIN8), which is shorter than this header's. Every field set below
	// lies in the first part of the structure.
	if (args->OutputDataSize < FIELD_OFFSET(DXGK_DRIVERCAPS, SupportNonVGA) + sizeof(BOOLEAN))
		return STATUS_BUFFER_TOO_SMALL;
	caps = args->pOutputData;
	RtlZeroMemory(caps, min(args->OutputDataSize, sizeof(*caps)));
	caps->WDDMVersion = DXGKDDI_WDDMv1_2;
	caps->HighestAcceptableAddress.QuadPart = -1;
	// The device is no VGA: no legacy ranges, the framebuffer is memory.
	caps->SupportNonVGA = TRUE;
	return STATUS_SUCCESS;
}

NTSTATUS ruxnwddm_query_child_relations(RUXNWDDM_ADAPTER *a, DXGK_CHILD_DESCRIPTOR *children,
					ULONG size)
{
	UNREFERENCED_PARAMETER(a);

	// The array has room for one more entry than there are children,
	// which stays zeroed as its end. Only our one entry is written.
	if (size < sizeof(*children) * RUXNWDDM_CHILDREN)
		return STATUS_BUFFER_TOO_SMALL;
	children[0].ChildDeviceType = TypeVideoOutput;
	// An external monitor, as viogpudo reports for a device that is not
	// the VGA one. Run rm2 showed Windows keeping an "internal" output
	// off while the basic display driver's own output was on.
	children[0].ChildCapabilities.HpdAwareness = HpdAwarenessInterruptible;
	children[0].ChildCapabilities.Type.VideoOutput.InterfaceTechnology =
		a->full ? D3DKMDT_VOT_DISPLAYPORT_EXTERNAL : D3DKMDT_VOT_HD15;
	children[0].ChildCapabilities.Type.VideoOutput.MonitorOrientationAwareness = D3DKMDT_MOA_NONE;
	children[0].ChildCapabilities.Type.VideoOutput.SupportsSdtvModes = FALSE;
	children[0].AcpiUid = 0;
	children[0].ChildUid = RUXNWDDM_TARGET_ID;
	return STATUS_SUCCESS;
}

NTSTATUS ruxnwddm_query_child_status(RUXNWDDM_ADAPTER *a, DXGK_CHILD_STATUS *status)
{
	if (status->ChildUid != RUXNWDDM_TARGET_ID)
		return STATUS_INVALID_PARAMETER;
	switch (status->Type) {
	case StatusConnection:
		status->HotPlug.Connected =
			(BOOLEAN)(a->started && InterlockedCompareExchange(&a->hotplug_connected, 0, 0) != 0);
		return STATUS_SUCCESS;
	case StatusRotation:
		status->Rotation.Angle = 0;
		return STATUS_SUCCESS;
	default:
		return STATUS_NOT_SUPPORTED;
	}
}
