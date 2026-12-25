/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Guesthouse-Bus v1.0 Windows 11 ARM64 Virtual HID Framework (VHF) input driver
 * (ghinput.sys, binding to child PDO GHBUS\INPUT).
 *
 * Consumes fixed 16-byte binary input events directly from the Normal
 * Write-Back cacheable BAR 4 SPSC input ring (offset GH_BUS_BAR4_INPUT_OFFSET,
 * 64 KiB, capacity 2048) triggered by MSI-X vector 4 (GH_BUS_MSIX_INPUT_BASE).
 *
 * Translates Linux/evdev keycodes, mouse buttons, relative motion, wheels, and
 * absolute tablet coordinates (0..32767) into composite HID reports submitted
 * through VHF:
 *   - Report ID 1: Boot/Standard Keyboard (Usage Page 0x07)
 *   - Report ID 2: Relative Mouse (Usage Page 0x01)
 *   - Report ID 3: Absolute Mouse / Tablet (Usage Page 0x01, Absolute X/Y)
 */

#include <initguid.h>
#include "ghbus.h"
#include <vhf.h>

#include "gh_input_hid_report.h"

/*
 * Drains queued BAR 4 input events into VHF HID reports, updates tail with
 * release ordering, rings the input doorbell if producer is parked, and
 * re-arms MSI-X coalescing with a full Dekker barrier.
 */
static VOID GhInputDrain(PGH_INPUT_CONTEXT Ctx)
{
	struct gh_ring_hdr *hdr = Ctx->Hdr;
	ULONG total = 0u;
	ULONG pass;
	BOOLEAN needWork = FALSE;

	if (!hdr)
		return;

	WdfSpinLockAcquire(Ctx->DrainLock);
	if (InterlockedCompareExchange(&Ctx->Removing, 0, 0) != 0) {
		WdfSpinLockRelease(Ctx->DrainLock);
		return;
	}

	for (pass = 0; pass < GH_INPUT_MAX_DRAIN_PASSES; pass++) {
		uint64_t head = GhLoadAcquire64(&hdr->head);
		uint64_t avail = GhRingAvailable(head, Ctx->Tail);
		ULONG batch = 0u;

		if (avail > (uint64_t)Ctx->Capacity) {
			DbgPrint("ghinput: ring desync (head=%llu tail=%llu cap=%u); resyncing\n",
				 (unsigned long long)head,
				 (unsigned long long)Ctx->Tail,
				 (unsigned int)Ctx->Capacity);
			Ctx->Tail = head;
			GhStoreRelease64(&hdr->tail, Ctx->Tail);
			avail = 0ULL;
		}

		while (avail > 0ULL && total < GH_INPUT_MAX_DRAIN_EVENTS) {
			struct gh_input_event ev;
			uint32_t slot = (uint32_t)(Ctx->Tail & (uint64_t)Ctx->Mask);

			RtlCopyMemory(&ev, &Ctx->Entries[slot], sizeof(ev));
			Ctx->Tail++;
			avail--;
			batch++;
			total++;

			GhInputDispatchEvent(Ctx, &ev);
		}

		if (batch > 0u) {
			GhInputSyncDirty(Ctx);
			GhStoreRelease64(&hdr->tail, Ctx->Tail);
			GhWriteOnce64(&hdr->cons_batches,
					GhReadOnce64(&hdr->cons_batches) + 1ULL);
			GhMb();
			if (GhReadOnce32(&hdr->prod_sleeping) != 0u) {
				Ctx->BusIf.RingDoorbell(Ctx->BusIf.InterfaceHeader.Context,
							GH_BUS_SVC_INPUT, 0u,
							(ULONG)Ctx->Tail);
			}
		}

		if (total >= GH_INPUT_MAX_DRAIN_EVENTS) {
			needWork = TRUE;
			break;
		}

		if (!GhRingArmIrqAndCheck(hdr, Ctx->Tail))
			break;
	}

	if (pass == GH_INPUT_MAX_DRAIN_PASSES)
		needWork = TRUE;

	WdfSpinLockRelease(Ctx->DrainLock);

	if (needWork && InterlockedCompareExchange(&Ctx->Removing, 0, 0) == 0)
		WdfWorkItemEnqueue(Ctx->DrainWorkItem);
}

static VOID NTAPI GhInputDrainWorkItem(_In_ WDFWORKITEM WorkItem)
{
	WDFDEVICE device = (WDFDEVICE)WdfWorkItemGetParentObject(WorkItem);
	PGH_INPUT_CONTEXT ctx = GhInputGetContext(device);

	GhInputDrain(ctx);
}

static VOID NTAPI GhInputMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PGH_INPUT_CONTEXT ctx = (PGH_INPUT_CONTEXT)Context;

	UNREFERENCED_PARAMETER(Vector);
	GhInputDrain(ctx);
}

static VOID NTAPI GhInputOnEpoch(_In_ PVOID Context, _In_ ULONG NewEpoch)
{
	PGH_INPUT_CONTEXT ctx = (PGH_INPUT_CONTEXT)Context;
	uint64_t head;
	uint64_t hdrTail;

	WdfSpinLockAcquire(ctx->DrainLock);
	if (InterlockedCompareExchange(&ctx->Removing, 0, 0) == 0 && ctx->Hdr) {
		head = GhLoadAcquire64(&ctx->Hdr->head);
		hdrTail = GhReadOnce64(&ctx->Hdr->tail);
		if (head - ctx->Tail > (uint64_t)ctx->Capacity || hdrTail != ctx->Tail) {
			ctx->Tail = (head - hdrTail <= (uint64_t)ctx->Capacity) ? hdrTail : head;
		}
		GhWriteOnce32(&ctx->Hdr->epoch, NewEpoch);

		/* Release any stuck keys/buttons across host restart */
		RtlZeroMemory(&ctx->KbdState, sizeof(ctx->KbdState));
		ctx->MouseState.Buttons = 0u;
		ctx->TabletState.Buttons = 0u;
		ctx->DirtyKbd = TRUE;
		ctx->DirtyMouse = TRUE;
		ctx->DirtyTablet = TRUE;
		GhInputSyncDirty(ctx);
	}
	WdfSpinLockRelease(ctx->DrainLock);

	GhInputDrain(ctx);
}

static VOID NTAPI GhInputVhfWriteReport(
	_In_ PVOID VhfClientContext,
	_In_ VHFOPERATIONHANDLE VhfOperationHandle,
	_In_ PVOID VhfOperationContext,
	_In_ PHID_XFER_PACKET HidTransferPacket)
{
	PGH_INPUT_CONTEXT ctx = (PGH_INPUT_CONTEXT)VhfClientContext;

	UNREFERENCED_PARAMETER(VhfOperationContext);

	if (HidTransferPacket && HidTransferPacket->reportId == GH_HID_REPORT_ID_KBD &&
	    HidTransferPacket->reportBuffer && HidTransferPacket->reportBufferLen >= 2u) {
		ctx->LedState = HidTransferPacket->reportBuffer[1];
	}
	VhfAsyncOperationComplete(VhfOperationHandle, STATUS_SUCCESS);
}

/* ------------------------------------------------------------------------
 * KMDF PnP / Power Callbacks for GHBUS\INPUT Child FDO
 * ------------------------------------------------------------------------ */

static NTSTATUS NTAPI GhInputEvtDevicePrepareHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesRaw,
	_In_ WDFCMRESLIST ResourcesTranslated)
{
	PGH_INPUT_CONTEXT ctx = GhInputGetContext(Device);
	struct gh_ring_hdr *hdr;
	uint32_t magic;
	uint32_t version;
	uint32_t svcId;
	uint32_t cap;
	uint32_t entrySize;
	uint32_t descOff;
	uint64_t head;
	uint64_t tail;
	VHF_CONFIG vhfCfg;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(ResourcesRaw);
	UNREFERENCED_PARAMETER(ResourcesTranslated);

	status = WdfFdoQueryForInterface(Device,
					 &GUID_GHBUS_INTERFACE_STANDARD,
					 (PINTERFACE)&ctx->BusIf,
					 sizeof(ctx->BusIf),
					 GHBUS_INTERFACE_VERSION,
					 NULL);
	if (!NT_SUCCESS(status))
		return status;
	ctx->BusIfAcquired = TRUE;

	status = ctx->BusIf.GetServiceDesc(ctx->BusIf.InterfaceHeader.Context,
					   GH_BUS_SVC_INPUT, &ctx->SvcDesc);
	if (!NT_SUCCESS(status))
		return status;

	hdr = (struct gh_ring_hdr *)ctx->BusIf.GetBar4Va(
		ctx->BusIf.InterfaceHeader.Context,
		GH_BUS_BAR4_INPUT_OFFSET,
		GH_BUS_BAR4_INPUT_SIZE);
	if (!hdr)
		return STATUS_NO_SUCH_DEVICE;

	magic = GhLoadAcquire32(&hdr->magic);
	version = GhReadOnce32(&hdr->version);
	svcId = GhReadOnce32(&hdr->service_id);
	cap = GhReadOnce32(&hdr->capacity);
	entrySize = GhReadOnce32(&hdr->entry_size);
	descOff = GhReadOnce32(&hdr->desc_offset);

	if (magic != GH_BUS_RING_MAGIC ||
	    version != GH_BUS_RING_VERSION ||
	    svcId != GH_BUS_SVC_INPUT ||
	    entrySize != GH_INPUT_SLICE_ENTRY_SIZE ||
	    cap != GH_INPUT_SLICE_CAPACITY ||
	    descOff != GH_INPUT_SLICE_DESC_OFFSET ||
	    !GhIsPowerOfTwo(cap) ||
	    (uint64_t)descOff + (uint64_t)cap * (uint64_t)entrySize > GH_BUS_BAR4_INPUT_SIZE) {
		DbgPrint("ghinput: invalid input ring hdr magic=%#x ver=%u svc=%u cap=%u\n",
			 (unsigned int)magic, (unsigned int)version,
			 (unsigned int)svcId, (unsigned int)cap);
		return STATUS_DEVICE_DATA_ERROR;
	}

	ctx->Hdr = hdr;
	ctx->Entries = (const struct gh_input_event *)((const UCHAR *)hdr + descOff);
	ctx->Capacity = cap;
	ctx->Mask = cap - 1u;

	head = GhLoadAcquire64(&hdr->head);
	tail = GhReadOnce64(&hdr->tail);
	if (head - tail > (uint64_t)cap) {
		tail = head;
		GhStoreRelease64(&hdr->tail, tail);
	}
	ctx->Tail = tail;

	/* Initialize Virtual HID Framework composite device */
	VHF_CONFIG_INIT(&vhfCfg,
			WdfDeviceWdmGetDeviceObject(Device),
			(USHORT)sizeof(GhInputHidReportDescriptor),
			(PUCHAR)GhInputHidReportDescriptor);
	vhfCfg.VhfClientContext = ctx;
	vhfCfg.VendorID = GH_BUS_PCI_VENDOR;
	vhfCfg.ProductID = GH_BUS_PCI_DEVICE;
	vhfCfg.VersionNumber = 0x0100u;
	vhfCfg.EvtVhfAsyncOperationWriteReport = GhInputVhfWriteReport;

	status = VhfCreate(&vhfCfg, &ctx->VhfHandle);
	if (!NT_SUCCESS(status)) {
		DbgPrint("ghinput: VhfCreate failed: %#x\n", (unsigned int)status);
		return status;
	}

	status = VhfStart(ctx->VhfHandle);
	if (!NT_SUCCESS(status)) {
		DbgPrint("ghinput: VhfStart failed: %#x\n", (unsigned int)status);
		VhfDelete(ctx->VhfHandle, TRUE);
		ctx->VhfHandle = NULL;
		return status;
	}
	ctx->VhfStarted = TRUE;

	ctx->MsixVector = (ctx->SvcDesc.msix_count > 0u) ?
			  (ULONG)ctx->SvcDesc.msix_base : GH_BUS_MSIX_INPUT_BASE;

	status = ctx->BusIf.RegisterEpochCallback(ctx->BusIf.InterfaceHeader.Context,
						  GH_BUS_SVC_INPUT,
						  GhInputOnEpoch, ctx);
	if (!NT_SUCCESS(status))
		goto err_vhf;
	ctx->EpochRegistered = TRUE;

	status = ctx->BusIf.RegisterMsixHandler(ctx->BusIf.InterfaceHeader.Context,
						ctx->MsixVector,
						NULL, GhInputMsixDpc, ctx);
	if (!NT_SUCCESS(status))
		goto err_epoch;
	ctx->MsixRegistered = TRUE;

	/* Advertise active keyboard/mouse/tablet capabilities */
	GhStoreRelease32(GhRingSvcStateU32(hdr, GH_INPUT_SVC_STATE_CAPS_OFF),
			   GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET |
				   GH_INPUT_CAP_KBD);
	GhStoreRelease32(GhRingSvcStateU32(hdr, GH_INPUT_SVC_STATE_ACTIVE_PTR_OFF),
			   GH_INPUT_POINTER_TABLET);

	InterlockedExchange(&ctx->Removing, 0);
	GhInputDrain(ctx);

	DbgPrint("ghinput: ready (cap=%u, msix=%u)\n",
		 (unsigned int)cap, (unsigned int)ctx->MsixVector);
	return STATUS_SUCCESS;

err_epoch:
	ctx->BusIf.UnregisterEpochCallback(ctx->BusIf.InterfaceHeader.Context,
					   GH_BUS_SVC_INPUT);
	ctx->EpochRegistered = FALSE;
err_vhf:
	VhfDelete(ctx->VhfHandle, TRUE);
	ctx->VhfHandle = NULL;
	ctx->VhfStarted = FALSE;
	return status;
}

static NTSTATUS NTAPI GhInputEvtDeviceReleaseHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesTranslated)
{
	PGH_INPUT_CONTEXT ctx = GhInputGetContext(Device);

	UNREFERENCED_PARAMETER(ResourcesTranslated);

	InterlockedExchange(&ctx->Removing, 1);

	if (ctx->Hdr) {
		GhWriteOnce32(&ctx->Hdr->irq_state, GH_IRQ_FIRED);
		GhMb();
	}

	if (ctx->BusIfAcquired) {
		if (ctx->MsixRegistered) {
			ctx->BusIf.UnregisterMsixHandler(
				ctx->BusIf.InterfaceHeader.Context,
				ctx->MsixVector);
			ctx->MsixRegistered = FALSE;
		}
		if (ctx->EpochRegistered) {
			ctx->BusIf.UnregisterEpochCallback(
				ctx->BusIf.InterfaceHeader.Context,
				GH_BUS_SVC_INPUT);
			ctx->EpochRegistered = FALSE;
		}
	}

	/* Ensure all in-flight MSI-X/epoch DPCs exit before deleting VHF/workitem */
	KeFlushQueuedDpcs();
	if (ctx->DrainLock) {
		WdfSpinLockAcquire(ctx->DrainLock);
		WdfSpinLockRelease(ctx->DrainLock);
	}

	if (ctx->DrainWorkItem)
		WdfWorkItemFlush(ctx->DrainWorkItem);

	if (ctx->VhfHandle) {
		VhfDelete(ctx->VhfHandle, TRUE);
		ctx->VhfHandle = NULL;
		ctx->VhfStarted = FALSE;
	}

	if (ctx->BusIfAcquired) {
		ctx->BusIf.InterfaceHeader.InterfaceDereference(
			ctx->BusIf.InterfaceHeader.Context);
		ctx->BusIfAcquired = FALSE;
	}

	ctx->Hdr = NULL;
	ctx->Entries = NULL;
	return STATUS_SUCCESS;
}

static NTSTATUS NTAPI GhInputEvtDeviceAdd(
	_In_ WDFDRIVER Driver,
	_Inout_ PWDFDEVICE_INIT DeviceInit)
{
	WDF_PNPPOWER_EVENT_CALLBACKS pnpCallbacks;
	WDF_OBJECT_ATTRIBUTES attrs;
	WDF_WORKITEM_CONFIG workCfg;
	WDFDEVICE device;
	PGH_INPUT_CONTEXT ctx;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(Driver);

	WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpCallbacks);
	pnpCallbacks.EvtDevicePrepareHardware = GhInputEvtDevicePrepareHardware;
	pnpCallbacks.EvtDeviceReleaseHardware = GhInputEvtDeviceReleaseHardware;
	WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpCallbacks);

	WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, GH_INPUT_CONTEXT);
	status = WdfDeviceCreate(&DeviceInit, &attrs, &device);
	if (!NT_SUCCESS(status))
		return status;

	ctx = GhInputGetContext(device);
	RtlZeroMemory(ctx, sizeof(*ctx));
	ctx->Device = device;

	WDF_OBJECT_ATTRIBUTES_INIT(&attrs);
	attrs.ParentObject = device;
	status = WdfSpinLockCreate(&attrs, &ctx->DrainLock);
	if (!NT_SUCCESS(status))
		return status;

	WDF_WORKITEM_CONFIG_INIT(&workCfg, GhInputDrainWorkItem);
	WDF_OBJECT_ATTRIBUTES_INIT(&attrs);
	attrs.ParentObject = device;
	status = WdfWorkItemCreate(&workCfg, &attrs, &ctx->DrainWorkItem);
	if (!NT_SUCCESS(status))
		return status;

	return STATUS_SUCCESS;
}

NTSTATUS NTAPI DriverEntry(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PUNICODE_STRING RegistryPath)
{
	WDF_DRIVER_CONFIG config;

	WDF_DRIVER_CONFIG_INIT(&config, GhInputEvtDeviceAdd);
	config.DriverPoolTag = GHBUS_POOL_TAG_INPUT;

	return WdfDriverCreate(DriverObject,
			       RegistryPath,
			       WDF_NO_OBJECT_ATTRIBUTES,
			       &config,
			       WDF_NO_HANDLE);
}
