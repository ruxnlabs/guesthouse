/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Guesthouse-Bus v1.0 Windows 11 ARM64 KMDF PCIe Bus FDO driver (ghbus.sys).
 *
 * Binds to Profil B Function 1 (PCI\VEN_1AF4&DEV_10F2&SUBSYS_4B425258),
 * sibling to ruxnwddm on Function 0 (1af4:10f1).
 *
 * Responsibilities:
 *   - Maps BAR 0 (512 KiB Device/Uncached MMIO via PAGE_READWRITE|PAGE_NOCACHE)
 *     and BAR 4 (64 MiB or VMM-configured Write-Back SHM via PAGE_READWRITE).
 *   - Validates GH_BUS_MAGIC and GH_BUS_PROTO_VER, negotiates global
 *     feature bits, reads the 16-entry BAR 0 Service Directory, locates the
 *     BAR 4 Admin Page, and asserts GH_BUS_STATUS_GUEST_OK.
 *   - Connects up to 32 MSI-X message interrupts and fans out ISR/DPC
 *     callbacks to registered service drivers (vector 0 handled internally
 *     for Admin/Epoch updates; vectors 4..26 dispatched to child services).
 *   - Enumerates dynamic KMDF child PDOs (GHBUS\INPUT, GHBUS\FS,
 *     GHBUS\STREAM, GHBUS\NET, GHBUS\AUDIO, GHBUS\MEMCTRL) for all
 *     host-advertised services and exports GUID_GHBUS_INTERFACE_STANDARD.
 */

#include <initguid.h>
#include "ghbus.h"

#define GHBUS_LOCALE_EN_US 0x0409u

/* Forward declarations */
NTSTATUS NTAPI DriverEntry(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PUNICODE_STRING RegistryPath);

static NTSTATUS NTAPI GhBusEvtDeviceAdd(
	_In_ WDFDRIVER Driver,
	_Inout_ PWDFDEVICE_INIT DeviceInit);

static NTSTATUS NTAPI GhBusEvtDevicePrepareHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesRaw,
	_In_ WDFCMRESLIST ResourcesTranslated);

static NTSTATUS NTAPI GhBusEvtDeviceReleaseHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesTranslated);

static NTSTATUS NTAPI GhBusEvtDeviceD0Entry(
	_In_ WDFDEVICE Device,
	_In_ WDF_POWER_DEVICE_STATE PreviousState);

static NTSTATUS NTAPI GhBusEvtDeviceD0Exit(
	_In_ WDFDEVICE Device,
	_In_ WDF_POWER_DEVICE_STATE TargetState);

static BOOLEAN NTAPI GhBusEvtInterruptIsr(
	_In_ WDFINTERRUPT Interrupt,
	_In_ ULONG MessageID);

static VOID NTAPI GhBusEvtInterruptDpc(
	_In_ WDFINTERRUPT Interrupt,
	_In_ WDFOBJECT AssociatedObject);

static NTSTATUS NTAPI GhBusEvtChildListCreateDevice(
	_In_ WDFCHILDLIST ChildList,
	_In_ PWDF_CHILD_IDENTIFICATION_DESCRIPTION_HEADER IdentificationDescription,
	_In_ PWDFDEVICE_INIT ChildInit);

static BOOLEAN NTAPI GhBusEvtChildListCompare(
	_In_ WDFCHILDLIST ChildList,
	_In_ PWDF_CHILD_IDENTIFICATION_DESCRIPTION_HEADER First,
	_In_ PWDF_CHILD_IDENTIFICATION_DESCRIPTION_HEADER Second);

#include "ghbus_core_children.h"

/* ------------------------------------------------------------------------
 * PnP / Power Hardware Lifecycle
 * ------------------------------------------------------------------------ */

static VOID GhBusUnmapHardware(PGHBUS_DEVICE_CONTEXT Bus)
{
	ULONG i;
	KIRQL irql;

	InterlockedExchange(&Bus->InterruptsConnected, 0);
	InterlockedExchange(&Bus->HardwareReady, 0);

	if (Bus->Bar0Va) {
		ULONG statusReg = GhBusReadReg32(Bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS);

		GhBusWriteReg32(Bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS,
				  statusReg & ~GH_BUS_STATUS_GUEST_OK);
	}

	GhBusIfUnregisterMsixHandler(Bus, GH_BUS_MSIX_ADMIN);

	KeAcquireSpinLock(&Bus->EpochLock, &irql);
	RtlZeroMemory(Bus->EpochSlots, sizeof(Bus->EpochSlots));
	KeReleaseSpinLock(&Bus->EpochLock, irql);

	KeAcquireSpinLock(&Bus->MsixLock, &irql);
	RtlZeroMemory(Bus->MsixTable, sizeof(Bus->MsixTable));
	KeReleaseSpinLock(&Bus->MsixLock, irql);

	/*
	 * Framework-owned WDFINTERRUPT objects are created once in EvtDeviceAdd
	 * and deleted automatically with the parent WDFDEVICE (never WdfObjectDelete).
	 */
	for (i = 0; i < Bus->NumInterrupts; i++) {
		if (Bus->Interrupts[i]) {
			PGHBUS_INTERRUPT_CONTEXT ictx =
				GhBusGetInterruptContext(Bus->Interrupts[i]);
			InterlockedExchange(&ictx->Pending, 0);
		}
	}
	KeFlushQueuedDpcs();
	Bus->NumVectors = 0u;

	Bus->AdminPage = NULL;

	if (Bus->Bar4Va) {
		MmUnmapIoSpace(Bus->Bar4Va, (SIZE_T)Bus->Bar4Len);
		Bus->Bar4Va = NULL;
		Bus->Bar4Len = 0ULL;
	}

	if (Bus->Bar0Va) {
		MmUnmapIoSpace((PVOID)(ULONG_PTR)Bus->Bar0Va, (SIZE_T)Bus->Bar0Len);
		Bus->Bar0Va = NULL;
		Bus->Bar0Len = 0ULL;
	}
}

static NTSTATUS NTAPI GhBusEvtDevicePrepareHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesRaw,
	_In_ WDFCMRESLIST ResourcesTranslated)
{
	PGHBUS_DEVICE_CONTEXT bus = GhBusGetDeviceContext(Device);
	ULONG resCount = WdfCmResourceListGetCount(ResourcesTranslated);
	PHYSICAL_ADDRESS memPhys[6];
	ULONG64 memLen[6];
	USHORT memFlags[6];
	ULONG memCount = 0u;
	ULONG bar0Idx = 0xFFFFFFFFu;
	ULONG bar4Idx = 0xFFFFFFFFu;
	ULONG i;
	ULONG magic;
	ULONG protoVer;
	ULONG devStatus;
	ULONG64 shmRegSize;
	ULONG64 supportedFeatures;
	ULONG64 adminOff;
	NTSTATUS status;

	RtlZeroMemory(memPhys, sizeof(memPhys));
	RtlZeroMemory(memLen, sizeof(memLen));
	RtlZeroMemory(memFlags, sizeof(memFlags));

	/* First pass: collect PCI memory BARs and count granted MSI-X vectors */
	bus->NumVectors = 0u;
	for (i = 0; i < resCount; i++) {
		PCM_PARTIAL_RESOURCE_DESCRIPTOR descTrans =
			WdfCmResourceListGetDescriptor(ResourcesTranslated, i);
		PCM_PARTIAL_RESOURCE_DESCRIPTOR descRaw =
			WdfCmResourceListGetDescriptor(ResourcesRaw, i);

		if (!descTrans || !descRaw)
			continue;

		if (descTrans->Type == CmResourceTypeMemory ||
		    descTrans->Type == CmResourceTypeMemoryLarge) {
			ULONG64 start = 0ULL;
			ULONG64 len = RtlCmDecodeMemIoResource(descTrans, &start);

			if (memCount < ARRAYSIZE(memPhys) && len > 0ULL) {
				memPhys[memCount].QuadPart = (LONGLONG)start;
				memLen[memCount] = len;
				memFlags[memCount] = descTrans->Flags;
				memCount++;
			}
		} else if (descTrans->Type == CmResourceTypeInterrupt &&
			   bus->NumVectors < bus->NumInterrupts) {
			ULONG msgCount = 1u;

			if ((descRaw->Flags & CM_RESOURCE_INTERRUPT_MESSAGE) != 0u &&
			    descRaw->u.MessageInterrupt.Raw.MessageCount > 0u) {
				msgCount = descRaw->u.MessageInterrupt.Raw.MessageCount;
			}
			if (bus->NumVectors + msgCount > bus->NumInterrupts)
				msgCount = bus->NumInterrupts - bus->NumVectors;
			bus->NumVectors += msgCount;
		}
	}

	/* Identify BAR 0 (non-prefetchable MMIO >= 512 KiB) */
	for (i = 0; i < memCount; i++) {
		if ((memFlags[i] & CM_RESOURCE_MEMORY_PREFETCHABLE) == 0u &&
		    memLen[i] >= GH_BUS_BAR0_SIZE) {
			bar0Idx = i;
			break;
		}
	}
	if (bar0Idx == 0xFFFFFFFFu && memCount > 0u && memLen[0] >= GH_BUS_BAR0_SIZE)
		bar0Idx = 0u;

	if (bar0Idx == 0xFFFFFFFFu) {
		DbgPrint("ghbus: BAR 0 MMIO resource (>= %#x B) not found\n",
			 (unsigned int)GH_BUS_BAR0_SIZE);
		status = STATUS_NO_SUCH_DEVICE;
		goto err_cleanup;
	}

	/* Map BAR 0 as Device / Uncached MMIO */
	bus->Bar0Phys = memPhys[bar0Idx];
	bus->Bar0Len = memLen[bar0Idx];
	bus->Bar0Va = (volatile UCHAR *)MmMapIoSpaceEx(
		bus->Bar0Phys,
		(SIZE_T)bus->Bar0Len,
		PAGE_READWRITE | PAGE_NOCACHE);
	if (!bus->Bar0Va) {
		DbgPrint("ghbus: MmMapIoSpaceEx(BAR 0) failed\n");
		status = STATUS_INSUFFICIENT_RESOURCES;
		goto err_cleanup;
	}

	/* Validate BAR 0 magic and ABI version */
	magic = GhBusReadReg32(bus->Bar0Va, GH_BUS_REG_MAGIC);
	if (magic != GH_BUS_MAGIC) {
		DbgPrint("ghbus: bad BAR 0 magic %#x (expected %#x)\n",
			 (unsigned int)magic, (unsigned int)GH_BUS_MAGIC);
		status = STATUS_NO_SUCH_DEVICE;
		goto err_cleanup;
	}

	protoVer = GhBusReadReg32(bus->Bar0Va, GH_BUS_REG_PROTO_VER);
	if ((protoVer >> 16) != GH_BUS_PROTO_MAJOR) {
		DbgPrint("ghbus: unsupported ABI version %u.%u (expected %u.x)\n",
			 (unsigned int)(protoVer >> 16),
			 (unsigned int)(protoVer & 0xFFFFu),
			 (unsigned int)GH_BUS_PROTO_MAJOR);
		status = STATUS_REVISION_MISMATCH;
		goto err_cleanup;
	}
	bus->ProtoVersion = protoVer;

	/* Identify BAR 4 SHM resource (prefetchable aperture; last BAR if BAR 2 present) */
	for (i = memCount; i > 0u; i--) {
		ULONG idx = i - 1u;

		if (idx == bar0Idx)
			continue;
		if ((memFlags[idx] & CM_RESOURCE_MEMORY_PREFETCHABLE) != 0u &&
		    memLen[idx] >= GH_BUS_PAGE_SIZE) {
			bar4Idx = idx;
			break;
		}
	}
	if (bar4Idx == 0xFFFFFFFFu) {
		for (i = memCount; i > 0u; i--) {
			ULONG idx = i - 1u;

			if (idx != bar0Idx && memLen[idx] >= GH_BUS_PAGE_SIZE) {
				bar4Idx = idx;
				break;
			}
		}
	}
	if (bar4Idx == 0xFFFFFFFFu) {
		DbgPrint("ghbus: BAR 4 SHM resource not found\n");
		status = STATUS_NO_SUCH_DEVICE;
		goto err_cleanup;
	}

	bus->Bar4Phys = memPhys[bar4Idx];
	bus->Bar4Len = memLen[bar4Idx];
	shmRegSize = GhBusReadReg64(bus->Bar0Va, GH_BUS_REG_SHM_BAR4_SIZE_LO);
	if (shmRegSize != 0ULL && shmRegSize < bus->Bar4Len)
		bus->Bar4Len = shmRegSize;

	/* Map BAR 4 as Normal Write-Back cacheable memory for ARM64 atomics */
	bus->Bar4Va = (UCHAR *)MmMapIoSpaceEx(
		bus->Bar4Phys,
		(SIZE_T)bus->Bar4Len,
		PAGE_READWRITE);
	if (!bus->Bar4Va) {
		DbgPrint("ghbus: MmMapIoSpaceEx(BAR 4, %llu B) failed\n",
			 (unsigned long long)bus->Bar4Len);
		status = STATUS_INSUFFICIENT_RESOURCES;
		goto err_cleanup;
	}

	if (bus->NumVectors == 0u) {
		DbgPrint("ghbus: no MSI-X interrupt vectors assigned\n");
		status = STATUS_INSUFFICIENT_RESOURCES;
		goto err_cleanup;
	}

	/* Negotiate 64-bit global features */
	bus->HostFeatures = GhBusReadReg64(bus->Bar0Va, GH_BUS_REG_FEATURES_LO);
	supportedFeatures = GH_BUS_F_MSIX |
			    GH_BUS_F_SHM_BAR4 |
			    GH_BUS_F_DIRECT_DOORBELL_PAGES |
			    GH_BUS_F_IRQ_COALESCE |
			    GH_BUS_F_CLOCK_SYNC |
			    GH_BUS_F_SVC_ADMIN |
			    GH_BUS_F_SVC_INPUT |
			    GH_BUS_F_SVC_FS |
			    GH_BUS_F_SVC_STREAM |
			    GH_BUS_F_SVC_NET |
			    GH_BUS_F_SVC_AUDIO |
			    GH_BUS_F_SVC_MEMCTRL;
	bus->GuestFeatures = bus->HostFeatures & supportedFeatures;
	GhBusWriteReg64(bus->Bar0Va, GH_BUS_REG_ACK_FEATURES_LO, bus->GuestFeatures);

	/* Read BAR 0 Service Directory (16 x 64 B at 0x1000..0x13FF) */
	bus->NumServices = GhBusReadReg32(bus->Bar0Va, GH_BUS_REG_NUM_SERVICES);
	if (bus->NumServices > GH_BUS_MAX_SERVICES)
		bus->NumServices = GH_BUS_MAX_SERVICES;

	for (i = 0; i < GH_BUS_MAX_SERVICES; i++)
		GhBusReadServiceDesc(bus, i, &bus->ServiceDescs[i]);

	/* Locate shared Admin Page inside BAR 4 */
	if (bus->ServiceDescs[GH_BUS_SVC_ADMIN].shm_size >= GH_BUS_ADMIN_PAGE_SIZE)
		adminOff = bus->ServiceDescs[GH_BUS_SVC_ADMIN].shm_offset;
	else
		adminOff = GH_BUS_BAR4_ADMIN_OFFSET;

	if (adminOff <= bus->Bar4Len &&
	    GH_BUS_ADMIN_PAGE_SIZE <= bus->Bar4Len - adminOff) {
		bus->AdminPage = (struct gh_admin_page *)(bus->Bar4Va + adminOff);
	}

	for (i = 0; i < GH_BUS_MAX_SERVICES; i++)
		bus->EpochSlots[i].LastEpoch = GhBusReadServiceEpoch(bus, i);

	/* Connect Admin MSI-X vector 0 for host epoch/reset notifications */
	status = GhBusIfRegisterMsixHandler(bus, GH_BUS_MSIX_ADMIN,
					      NULL, GhBusAdminDpc, bus);
	if (!NT_SUCCESS(status)) {
		DbgPrint("ghbus: failed to bind Admin MSI-X vector 0: %#x\n",
			 (unsigned int)status);
		goto err_cleanup;
	}

	InterlockedExchange(&bus->HardwareReady, 1);

	/* Complete guest readiness handshake in DEVICE_STATUS */
	devStatus = GhBusReadReg32(bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS);
	if ((devStatus & GH_BUS_STATUS_HOST_READY) == 0u) {
		DbgPrint("ghbus: host HOST_READY bit not yet set (status=%#x)\n",
			 (unsigned int)devStatus);
	}
	GhBusWriteReg32(bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS,
			  (devStatus & ~GH_BUS_STATUS_RESET_REQ) |
				  GH_BUS_STATUS_GUEST_OK);

	/* Enumerate KMDF child PDOs for all enabled services */
	status = GhBusEnumerateChildren(bus);
	if (!NT_SUCCESS(status))
		goto err_cleanup;

	DbgPrint("ghbus: v%u.%u ready: BAR0=%llu KiB NC, BAR4=%llu MiB WB, %u MSI-X vectors, features=%#llx (ack=%#llx)\n",
		 (unsigned int)(protoVer >> 16),
		 (unsigned int)(protoVer & 0xFFFFu),
		 (unsigned long long)(bus->Bar0Len >> 10),
		 (unsigned long long)(bus->Bar4Len >> 20),
		 (unsigned int)bus->NumVectors,
		 (unsigned long long)bus->HostFeatures,
		 (unsigned long long)bus->GuestFeatures);
	return STATUS_SUCCESS;

err_cleanup:
	GhBusUnmapHardware(bus);
	return status;
}

static NTSTATUS NTAPI GhBusEvtDeviceReleaseHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesTranslated)
{
	PGHBUS_DEVICE_CONTEXT bus = GhBusGetDeviceContext(Device);

	UNREFERENCED_PARAMETER(ResourcesTranslated);

	GhBusUnmapHardware(bus);
	return STATUS_SUCCESS;
}

static NTSTATUS NTAPI GhBusEvtDeviceD0Entry(
	_In_ WDFDEVICE Device,
	_In_ WDF_POWER_DEVICE_STATE PreviousState)
{
	PGHBUS_DEVICE_CONTEXT bus = GhBusGetDeviceContext(Device);

	InterlockedExchange(&bus->InterruptsConnected, 1);

	if (bus->Bar0Va && InterlockedCompareExchange(&bus->HardwareReady, 0, 0)) {
		ULONG statusReg = GhBusReadReg32(bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS);

		GhBusWriteReg32(bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS,
				  (statusReg & ~GH_BUS_STATUS_RESET_REQ) |
					  GH_BUS_STATUS_GUEST_OK);
		if (PreviousState != WdfPowerDeviceD3Final)
			GhBusAdminDpc(bus, GH_BUS_MSIX_ADMIN);
	}
	return STATUS_SUCCESS;
}

static NTSTATUS NTAPI GhBusEvtDeviceD0Exit(
	_In_ WDFDEVICE Device,
	_In_ WDF_POWER_DEVICE_STATE TargetState)
{
	PGHBUS_DEVICE_CONTEXT bus = GhBusGetDeviceContext(Device);

	UNREFERENCED_PARAMETER(TargetState);

	InterlockedExchange(&bus->InterruptsConnected, 0);

	if (bus->Bar0Va) {
		ULONG statusReg = GhBusReadReg32(bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS);

		GhBusWriteReg32(bus->Bar0Va, GH_BUS_REG_DEVICE_STATUS,
				  statusReg & ~GH_BUS_STATUS_GUEST_OK);
	}
	return STATUS_SUCCESS;
}

/* ------------------------------------------------------------------------
 * KMDF Driver Entry & Device Add
 * ------------------------------------------------------------------------ */

static NTSTATUS NTAPI GhBusEvtDeviceAdd(
	_In_ WDFDRIVER Driver,
	_Inout_ PWDFDEVICE_INIT DeviceInit)
{
	WDF_PNPPOWER_EVENT_CALLBACKS pnpCallbacks;
	WDF_CHILD_LIST_CONFIG childConfig;
	WDF_OBJECT_ATTRIBUTES devAttrs;
	WDFDEVICE device;
	PGHBUS_DEVICE_CONTEXT bus;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(Driver);

	WdfDeviceInitSetDeviceType(DeviceInit, FILE_DEVICE_BUS_EXTENDER);

	WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpCallbacks);
	pnpCallbacks.EvtDevicePrepareHardware = GhBusEvtDevicePrepareHardware;
	pnpCallbacks.EvtDeviceReleaseHardware = GhBusEvtDeviceReleaseHardware;
	pnpCallbacks.EvtDeviceD0Entry = GhBusEvtDeviceD0Entry;
	pnpCallbacks.EvtDeviceD0Exit = GhBusEvtDeviceD0Exit;
	WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpCallbacks);

	WDF_CHILD_LIST_CONFIG_INIT(&childConfig,
				   sizeof(GHBUS_PDO_IDENTIFICATION_DESCRIPTION),
				   GhBusEvtChildListCreateDevice);
	childConfig.EvtChildListIdentificationDescriptionCompare =
		GhBusEvtChildListCompare;
	WdfFdoInitSetDefaultChildListConfig(DeviceInit, &childConfig,
					    WDF_NO_OBJECT_ATTRIBUTES);

	WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&devAttrs, GHBUS_DEVICE_CONTEXT);
	status = WdfDeviceCreate(&DeviceInit, &devAttrs, &device);
	if (!NT_SUCCESS(status))
		return status;

	bus = GhBusGetDeviceContext(device);
	RtlZeroMemory(bus, sizeof(*bus));
	bus->Device = device;
	KeInitializeSpinLock(&bus->MsixLock);
	KeInitializeSpinLock(&bus->EpochLock);

	/*
	 * Pre-create one WDFINTERRUPT per supported MSI-X message (0..31).
	 * KMDF maps them sequentially to the PnP-assigned message resources
	 * and automatically deletes them when the parent WDFDEVICE is deleted.
	 */
	{
		ULONG vec;

		for (vec = 0; vec < GHBUS_MAX_MSIX_VECTORS; vec++) {
			WDF_INTERRUPT_CONFIG intrConfig;
			WDF_OBJECT_ATTRIBUTES intrAttrs;
			WDFINTERRUPT intr = NULL;
			PGHBUS_INTERRUPT_CONTEXT ictx;

			WDF_INTERRUPT_CONFIG_INIT(&intrConfig,
						  GhBusEvtInterruptIsr,
						  GhBusEvtInterruptDpc);
			WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(
				&intrAttrs, GHBUS_INTERRUPT_CONTEXT);

			status = WdfInterruptCreate(device, &intrConfig, &intrAttrs, &intr);
			if (!NT_SUCCESS(status))
				return status;

			ictx = GhBusGetInterruptContext(intr);
			ictx->Bus = bus;
			ictx->VectorIndex = vec;
			ictx->Pending = 0;
			bus->Interrupts[vec] = intr;
		}
		bus->NumInterrupts = GHBUS_MAX_MSIX_VECTORS;
	}

	return STATUS_SUCCESS;
}

NTSTATUS NTAPI DriverEntry(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PUNICODE_STRING RegistryPath)
{
	WDF_DRIVER_CONFIG config;

	WDF_DRIVER_CONFIG_INIT(&config, GhBusEvtDeviceAdd);
	config.DriverPoolTag = GHBUS_POOL_TAG_CORE;

	return WdfDriverCreate(DriverObject,
			       RegistryPath,
			       WDF_NO_OBJECT_ATTRIBUTES,
			       &config,
			       WDF_NO_HANDLE);
}
