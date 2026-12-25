/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Internal header for the Windows 11 ARM64 KMDF Guesthouse-Bus v1.0 driver suite
 * (Profil B Function 1: PCI\VEN_1AF4&DEV_10F2&SUBSYS_4B425258).
 *
 * Defines:
 *   - BAR 0 Device/Uncached MMIO register accessors (READ/WRITE_REGISTER_ULONG)
 *   - ARM64 memory barriers and BAR 4 Write-Back SHM atomic ring accessors
 *   - 32-vector MSI-X dispatch table and per-service epoch callback table
 *   - KMDF FDO / PDO device contexts and child PDO enumeration descriptors
 *   - Parent-to-child bus interface (GUID_GHBUS_INTERFACE_STANDARD)
 */

#ifndef GHBUS_H
#define GHBUS_H

#include <ntddk.h>
#ifndef GHBUS_NO_WDF
#ifndef WDF_TYPE_DEFAULT_SECTION_NAME
#define WDF_TYPE_DEFAULT_SECTION_NAME ".rdata"
#endif
#include <wdf.h>
#endif

#include "guesthouse_bus_proto.h"

/* Pool allocation tags (little-endian 4-byte ASCII) */
#define GHBUS_POOL_TAG_CORE    ((ULONG)'subG')
#define GHBUS_POOL_TAG_INPUT   ((ULONG)'pniG')
#define GHBUS_POOL_TAG_STREAM  ((ULONG)'rtsG')
#define GHBUS_POOL_TAG_NET     ((ULONG)'tenG')
#define GHBUS_POOL_TAG_AUDIO   ((ULONG)'duaG')

/* Bus interface versioning */
#define GHBUS_INTERFACE_VERSION 1u
#define GH_BUS_ABI_VERSION      GH_BUS_PROTO_VER

/* Maximum MSI-X message interrupt objects connected by the bus FDO */
#define GHBUS_MAX_MSIX_VECTORS  GH_BUS_MSIX_VECTORS_DEFAULT /* 32 */

/* Hardware IDs enumerated by the Guesthouse-Bus FDO */
#define GHBUS_PCI_HWID          L"PCI\\VEN_1AF4&DEV_10F2&SUBSYS_4B425258"
#define GHBUS_HWID_INPUT        L"GHBUS\\INPUT"
#define GHBUS_HWID_FS           L"GHBUS\\FS"
#define GHBUS_HWID_STREAM       L"GHBUS\\STREAM"
#define GHBUS_HWID_NET          L"GHBUS\\NET"
#define GHBUS_HWID_AUDIO        L"GHBUS\\AUDIO"
#define GHBUS_HWID_MEMCTRL      L"GHBUS\\MEMCTRL"

/* Win32 Stream device object and symbolic link names */
#define GH_STREAM_DEV_AGENT     L"\\Device\\GuesthouseAgent"
#define GH_STREAM_LNK_AGENT     L"\\DosDevices\\GuesthouseAgent"
#define GH_STREAM_DEV_CLIPBOARD L"\\Device\\GuesthouseClipboard"
#define GH_STREAM_LNK_CLIPBOARD L"\\DosDevices\\GuesthouseClipboard"
#define GH_STREAM_DEV_DROP      L"\\Device\\GuesthouseDrop"
#define GH_STREAM_LNK_DROP      L"\\DosDevices\\GuesthouseDrop"
#define GH_STREAM_DEV_VDEC      L"\\Device\\GuesthouseVdec"
#define GH_STREAM_LNK_VDEC      L"\\DosDevices\\GuesthouseVdec"
#define GH_STREAM_DEV_APPS      L"\\Device\\GuesthouseApps"
#define GH_STREAM_LNK_APPS      L"\\DosDevices\\GuesthouseApps"
#define GH_STREAM_DEV_SHARE     L"\\Device\\GuesthouseShare"
#define GH_STREAM_LNK_SHARE     L"\\DosDevices\\GuesthouseShare"

/* Virtio-serial compatibility symbolic links matching Linux udev rules */
#define GH_STREAM_COMPAT_AGENT     L"\\DosDevices\\com.ruxn.guesthouse.agent"
#define GH_STREAM_COMPAT_CLIPBOARD L"\\DosDevices\\com.ruxn.guesthouse.clipboard"
#define GH_STREAM_COMPAT_DROP      L"\\DosDevices\\com.ruxn.guesthouse.drop"
#define GH_STREAM_COMPAT_VDEC      L"\\DosDevices\\com.ruxn.guesthouse.vdec"
#define GH_STREAM_COMPAT_APPS      L"\\DosDevices\\com.ruxn.guesthouse.apps"
#define GH_STREAM_COMPAT_SHARE     L"\\DosDevices\\com.ruxn.guesthouse.share"

/* Legacy Win32 and kernel compatibility symbolic links for older guest tools */
#define GH_STREAM_LEGACY_LNK_AGENT     L"\\DosDevices\\KosmAgent"
#define GH_STREAM_LEGACY_LNK_CLIPBOARD L"\\DosDevices\\KosmClipboard"
#define GH_STREAM_LEGACY_LNK_DROP      L"\\DosDevices\\KosmDrop"
#define GH_STREAM_LEGACY_LNK_VDEC      L"\\DosDevices\\KosmVdec"
#define GH_STREAM_LEGACY_LNK_APPS      L"\\DosDevices\\KosmApps"
#define GH_STREAM_LEGACY_LNK_SHARE     L"\\DosDevices\\KosmShare"
#define GH_STREAM_LEGACY_DEV_VDEC      L"\\Device\\KosmVdec"

/* {4B4F534D-4255-5331-8000-000000000001} */
DEFINE_GUID(GUID_GHBUS_INTERFACE_STANDARD,
	    0x4B4F534Du, 0x4255u, 0x5331u,
	    0x80u, 0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x01u);

/* {4B4F534D-5354-524D-8000-000000000004} */
DEFINE_GUID(GUID_DEVINTERFACE_GH_STREAM,
	    0x4B4F534Du, 0x5354u, 0x524Du,
	    0x80u, 0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x00u, 0x04u);

/* Stream channel query IOCTL */
#define IOCTL_GH_STREAM_GET_INFO \
	CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801u, METHOD_BUFFERED, FILE_READ_ACCESS)

typedef struct _GH_STREAM_CHANNEL_INFO {
	uint32_t ChannelId;
	uint32_t TxRingSize;
	uint32_t RxRingSize;
	uint32_t HostConnected;
	uint32_t DirectShm;
	uint32_t Epoch;
	uint64_t TxPendingBytes;
	uint64_t RxAvailableBytes;
} GH_STREAM_CHANNEL_INFO, *PGH_STREAM_CHANNEL_INFO;

/* ------------------------------------------------------------------------
 * BAR 0 Device/Uncached MMIO Register Accessors
 * ------------------------------------------------------------------------ */

static inline ULONG GhBusReadReg32(volatile UCHAR *Bar0, ULONG Offset)
{
	return READ_REGISTER_ULONG((volatile ULONG *)(Bar0 + Offset));
}

static inline VOID GhBusWriteReg32(volatile UCHAR *Bar0, ULONG Offset, ULONG Value)
{
	WRITE_REGISTER_ULONG((volatile ULONG *)(Bar0 + Offset), Value);
}

static inline ULONG64 GhBusReadReg64(volatile UCHAR *Bar0, ULONG OffsetLo)
{
	ULONG lo = GhBusReadReg32(Bar0, OffsetLo);
	ULONG hi = GhBusReadReg32(Bar0, OffsetLo + 4u);

	return ((ULONG64)hi << 32) | (ULONG64)lo;
}

static inline VOID GhBusWriteReg64(volatile UCHAR *Bar0, ULONG OffsetLo, ULONG64 Value)
{
	GhBusWriteReg32(Bar0, OffsetLo, (ULONG)(Value & 0xFFFFFFFFULL));
	GhBusWriteReg32(Bar0, OffsetLo + 4u, (ULONG)(Value >> 32));
}

/* ------------------------------------------------------------------------
 * ARM64 Memory Barriers & BAR 4 Write-Back SHM Atomic Ring Accessors
 *
 * BAR 4 is mapped Normal Write-Back (MmMapIoSpaceEx(..., PAGE_READWRITE)).
 * On ARM64, KeMemoryBarrier() emits a full inner-shareable barrier (dmb ish),
 * preserving acquire/release and Dekker flag ordering with macOS host threads.
 * ------------------------------------------------------------------------ */

static inline VOID GhMb(VOID)
{
	KeMemoryBarrier();
}

static inline uint32_t GhReadOnce32(const volatile uint32_t *Ptr)
{
	return *Ptr;
}

static inline VOID GhWriteOnce32(volatile uint32_t *Ptr, uint32_t Val)
{
	*Ptr = Val;
}

static inline uint64_t GhReadOnce64(const volatile uint64_t *Ptr)
{
	return *Ptr;
}

static inline VOID GhWriteOnce64(volatile uint64_t *Ptr, uint64_t Val)
{
	*Ptr = Val;
}

static inline uint32_t GhLoadAcquire32(const volatile uint32_t *Ptr)
{
	uint32_t val = *Ptr;

	KeMemoryBarrier();
	return val;
}

static inline VOID GhStoreRelease32(volatile uint32_t *Ptr, uint32_t Val)
{
	KeMemoryBarrier();
	*Ptr = Val;
}

static inline uint64_t GhLoadAcquire64(const volatile uint64_t *Ptr)
{
	uint64_t val = *Ptr;

	KeMemoryBarrier();
	return val;
}

static inline VOID GhStoreRelease64(volatile uint64_t *Ptr, uint64_t Val)
{
	KeMemoryBarrier();
	*Ptr = Val;
}

static inline BOOLEAN GhIsPowerOfTwo(uint32_t Val)
{
	return (Val != 0u) && ((Val & (Val - 1u)) == 0u);
}

static inline uint32_t GhAlignUp32(uint32_t Val, uint32_t Align)
{
	return (Val + (Align - 1u)) & ~(Align - 1u);
}

static inline volatile uint32_t *GhRingSvcStateU32(struct gh_ring_hdr *Hdr,
						     uint32_t Offset)
{
	return (volatile uint32_t *)(Hdr->svc_state + Offset);
}

static inline uint64_t GhRingAvailable(uint64_t Head, uint64_t Tail)
{
	return Head - Tail;
}

/*
 * Dekker IRQ re-arm: transitions irq_state to GH_IRQ_ARMED, issues a full
 * memory barrier, and re-reads head to catch items produced during the window.
 * Returns TRUE if new items arrived after arming.
 */
static inline BOOLEAN GhRingArmIrqAndCheck(struct gh_ring_hdr *Hdr,
					     uint64_t ConsumedTail)
{
	GhStoreRelease32(&Hdr->irq_state, GH_IRQ_ARMED);
	GhMb();
	return GhLoadAcquire64(&Hdr->head) != ConsumedTail;
}

/*
 * Power-of-two circular byte-ring write helper (wrap-split copy).
 * Advances *HeadIo by Bytes; caller publishes *HeadIo via GhStoreRelease64.
 */
static inline VOID GhRingByteWrite(UCHAR *RingData, uint32_t RingCap,
				     uint32_t RingMask, uint64_t *HeadIo,
				     const UCHAR *Src, SIZE_T Bytes)
{
	SIZE_T pos = (SIZE_T)(*HeadIo & (uint64_t)RingMask);
	SIZE_T first = ((SIZE_T)RingCap - pos);

	if (first > Bytes)
		first = Bytes;

	RtlCopyMemory(RingData + pos, Src, first);
	if (Bytes > first)
		RtlCopyMemory(RingData, Src + first, Bytes - first);
	*HeadIo += (uint64_t)Bytes;
}

/*
 * Power-of-two circular byte-ring read helper (wrap-split copy).
 * Advances *TailIo by Bytes; caller publishes *TailIo via GhStoreRelease64.
 */
static inline VOID GhRingByteRead(const UCHAR *RingData, uint32_t RingCap,
				    uint32_t RingMask, uint64_t *TailIo,
				    UCHAR *Dst, SIZE_T Bytes)
{
	SIZE_T pos = (SIZE_T)(*TailIo & (uint64_t)RingMask);
	SIZE_T first = ((SIZE_T)RingCap - pos);

	if (first > Bytes)
		first = Bytes;

	RtlCopyMemory(Dst, RingData + pos, first);
	if (Bytes > first)
		RtlCopyMemory(Dst + first, RingData, Bytes - first);
	*TailIo += (uint64_t)Bytes;
}

/* ------------------------------------------------------------------------
 * MSI-X Vector Dispatch & Epoch Callback Interface
 * ------------------------------------------------------------------------ */

typedef BOOLEAN (NTAPI *PFN_GHBUS_MSIX_ISR)(
	_In_ PVOID Context,
	_In_ ULONG Vector);

typedef VOID (NTAPI *PFN_GHBUS_MSIX_DPC)(
	_In_ PVOID Context,
	_In_ ULONG Vector);

typedef VOID (NTAPI *PFN_GHBUS_EPOCH_CB)(
	_In_ PVOID Context,
	_In_ ULONG NewEpoch);

typedef struct _GHBUS_MSIX_SLOT {
	PFN_GHBUS_MSIX_ISR IsrCallback;
	PFN_GHBUS_MSIX_DPC DpcCallback;
	PVOID                Context;
	volatile LONG        Registered;
	volatile LONG64      InterruptCount;
} GHBUS_MSIX_SLOT, *PGHBUS_MSIX_SLOT;

typedef struct _GHBUS_EPOCH_SLOT {
	PFN_GHBUS_EPOCH_CB Callback;
	PVOID                Context;
	ULONG                LastEpoch;
} GHBUS_EPOCH_SLOT, *PGHBUS_EPOCH_SLOT;

/* Parent-to-child bus interface exported on each enumerated child PDO */
typedef VOID (NTAPI *PFN_GHBUS_RING_DOORBELL)(
	_In_ PVOID Context,
	_In_ ULONG ServiceId,
	_In_ ULONG QueueId,
	_In_ ULONG Value);

typedef PVOID (NTAPI *PFN_GHBUS_GET_BAR4_VA)(
	_In_ PVOID Context,
	_In_ ULONG64 Offset,
	_In_ ULONG64 Length);

typedef NTSTATUS (NTAPI *PFN_GHBUS_REGISTER_MSIX)(
	_In_ PVOID Context,
	_In_ ULONG Vector,
	_In_opt_ PFN_GHBUS_MSIX_ISR IsrCallback,
	_In_opt_ PFN_GHBUS_MSIX_DPC DpcCallback,
	_In_opt_ PVOID CbContext);

typedef VOID (NTAPI *PFN_GHBUS_UNREGISTER_MSIX)(
	_In_ PVOID Context,
	_In_ ULONG Vector);

typedef NTSTATUS (NTAPI *PFN_GHBUS_REGISTER_EPOCH)(
	_In_ PVOID Context,
	_In_ ULONG ServiceId,
	_In_ PFN_GHBUS_EPOCH_CB Callback,
	_In_opt_ PVOID CbContext);

typedef VOID (NTAPI *PFN_GHBUS_UNREGISTER_EPOCH)(
	_In_ PVOID Context,
	_In_ ULONG ServiceId);

typedef NTSTATUS (NTAPI *PFN_GHBUS_GET_SVC_DESC)(
	_In_ PVOID Context,
	_In_ ULONG ServiceId,
	_Out_ struct gh_svc_desc *OutDesc);

typedef const struct gh_admin_page *(NTAPI *PFN_GHBUS_GET_ADMIN_PAGE)(
	_In_ PVOID Context);

typedef ULONG (NTAPI *PFN_GHBUS_GET_MSIX_COUNT)(
	_In_ PVOID Context);

typedef struct _GHBUS_INTERFACE_STANDARD {
	INTERFACE                    InterfaceHeader;
	PFN_GHBUS_RING_DOORBELL    RingDoorbell;
	PFN_GHBUS_GET_BAR4_VA      GetBar4Va;
	PFN_GHBUS_REGISTER_MSIX    RegisterMsixHandler;
	PFN_GHBUS_UNREGISTER_MSIX  UnregisterMsixHandler;
	PFN_GHBUS_REGISTER_EPOCH   RegisterEpochCallback;
	PFN_GHBUS_UNREGISTER_EPOCH UnregisterEpochCallback;
	PFN_GHBUS_GET_SVC_DESC     GetServiceDesc;
	PFN_GHBUS_GET_ADMIN_PAGE   GetAdminPage;
	PFN_GHBUS_GET_MSIX_COUNT   GetMsixVectorCount;
} GHBUS_INTERFACE_STANDARD, *PGHBUS_INTERFACE_STANDARD;

/* ------------------------------------------------------------------------
 * KMDF Bus FDO, Interrupt, and Child PDO Context Structures
 * ------------------------------------------------------------------------ */

#ifndef GHBUS_NO_WDF

typedef struct _GHBUS_DEVICE_CONTEXT {
	WDFDEVICE Device;

	/* BAR 0: 512 KiB Device/Uncached MMIO (Page 0 regs, Doorbells, MSI-X) */
	PHYSICAL_ADDRESS Bar0Phys;
	volatile UCHAR  *Bar0Va;
	ULONG64          Bar0Len;

	/* BAR 4: 64 MiB (or VMM-configured) Normal Write-Back SHM */
	PHYSICAL_ADDRESS Bar4Phys;
	UCHAR           *Bar4Va;
	ULONG64          Bar4Len;

	/* Shared Admin Page mapped inside BAR 4 */
	struct gh_admin_page *AdminPage;

	/* Negotiated protocol metadata & BAR 0 Service Directory cache */
	ULONG                ProtoVersion;
	ULONG64              HostFeatures;
	ULONG64              GuestFeatures;
	ULONG                NumServices;
	struct gh_svc_desc ServiceDescs[GH_BUS_MAX_SERVICES];

	/* Pre-allocated MSI-X interrupt objects (created once in EvtDeviceAdd) */
	ULONG             NumInterrupts;
	ULONG             NumVectors;
	WDFINTERRUPT      Interrupts[GHBUS_MAX_MSIX_VECTORS];
	KSPIN_LOCK        MsixLock;
	GHBUS_MSIX_SLOT MsixTable[GHBUS_MAX_MSIX_VECTORS];

	/* Per-service host restart epoch notifications */
	KSPIN_LOCK         EpochLock;
	GHBUS_EPOCH_SLOT EpochSlots[GH_BUS_MAX_SERVICES];

	/* Bus lifecycle state */
	volatile LONG HardwareReady;
	volatile LONG InterruptsConnected;
	volatile LONG ReferenceCount;
} GHBUS_DEVICE_CONTEXT, *PGHBUS_DEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(GHBUS_DEVICE_CONTEXT, GhBusGetDeviceContext)

typedef struct _GHBUS_INTERRUPT_CONTEXT {
	PGHBUS_DEVICE_CONTEXT Bus;
	ULONG                   VectorIndex;
	volatile LONG           Pending;
} GHBUS_INTERRUPT_CONTEXT, *PGHBUS_INTERRUPT_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(GHBUS_INTERRUPT_CONTEXT, GhBusGetInterruptContext)

typedef struct _GHBUS_PDO_IDENTIFICATION_DESCRIPTION {
	WDF_CHILD_IDENTIFICATION_DESCRIPTION_HEADER Header;
	ULONG                                       ServiceId;
	struct gh_svc_desc                        Desc;
} GHBUS_PDO_IDENTIFICATION_DESCRIPTION, *PGHBUS_PDO_IDENTIFICATION_DESCRIPTION;

typedef struct _GHBUS_PDO_CONTEXT {
	PGHBUS_DEVICE_CONTEXT Bus;
	ULONG                   ServiceId;
	struct gh_svc_desc    Desc;
} GHBUS_PDO_CONTEXT, *PGHBUS_PDO_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(GHBUS_PDO_CONTEXT, GhBusGetPdoContext)

#endif /* !GHBUS_NO_WDF */

#endif /* GHBUS_H */
