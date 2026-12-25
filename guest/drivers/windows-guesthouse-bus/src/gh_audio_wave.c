/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Guesthouse-Bus v1.0 Windows 11 ARM64 WaveRT / PortCls audio driver
 * (ghaudio.sys, binding to child PDO GHBUS\AUDIO).
 *
 * Bridges Windows WaveRT 48 kHz 16-bit stereo (and optional 32-bit float) PCM
 * playback/capture directly to the Normal Write-Back BAR 4 Audio slice
 * (GH_BUS_BAR4_AUDIO_OFFSET, 2 MiB):
 *   - Page 0 (+0x00000): struct gh_audio_header (capabilities, format,
 *     atomic mixer_volume 0..255, atomic mixer_muted 0|1, playback/capture active)
 *   - +0x10000: Playback 512 KiB SPSC PCM ring (Doorbell 0, MSI-X 24)
 *   - +0xA0000: Capture  512 KiB SPSC PCM ring (Doorbell 1, MSI-X 25)
 *
 * Exposes standard PortCls COM subdevices:
 *   - GhWaveRT   (IPortWaveRT + IMiniportWaveRT + IMiniportWaveRTStreamNotification)
 *   - GhTopology (IPortTopology + IMiniportTopology with Volume & Mute nodes)
 *
 * On-demand stream lifecycle matches mac/guesthouse-bus-host/src/audio.rs:
 *   - Playback and capture remain inactive at boot (0 idle wakeups/s).
 *   - A 500 ms silence/idle auto-stop timer clears playback_active and notifies
 *     the host doorbell so CoreAudio's AudioUnit stops cleanly during silence,
 *     resuming on-demand when active PCM frames arrive.
 *
 * WASAPI writes just ahead of the position it is told, so playback takes from
 * the cyclic buffer only what lies behind that position. The cushion against a
 * late interrupt is the BAR 4 ring, which starts with silence in it.
 */

#define GHBUS_NO_WDF 1

#include <initguid.h>
#include "ghbus.h"
#include <portcls.h>

#define GH_AUDIO_WAVERT_BUF_BYTES        (64u * 1024u)
#define GH_AUDIO_TARGET_INFLIGHT_FRAMES  1024u
#define GH_AUDIO_IDLE_STOP_MS            500u  /* matches host audio.rs SILENCE_TIMEOUT_NS */
#define GH_AUDIO_IDLE_POLL_MS            100u
#define GH_AUDIO_SILENT_POLL_MS          10u   /* moves a silent stream on while CoreAudio is parked */
#define GH_AUDIO_HELD_POLL_MS            1u    /* brings a position on that waited for an event */

/* Windows KSPROPERTY_AUDIO_VOLUMELEVEL fixed-point 16.16 dB range (-96 dB .. 0 dB) */
#define GH_AUDIO_DB_MIN               (-96 * 65536)
#define GH_AUDIO_DB_MAX               0
#define GH_AUDIO_DB_STEP              (65536 / 2) /* 0.5 dB step */

/* WaveRT filter pin IDs */
#define GH_WAVE_PIN_RENDER_HOST       0u
#define GH_WAVE_PIN_RENDER_BRIDGE     1u
#define GH_WAVE_PIN_CAPTURE_BRIDGE    2u
#define GH_WAVE_PIN_CAPTURE_HOST      3u

/* Topology filter pin IDs */
#define GH_TOPO_PIN_RENDER_BRIDGE     0u
#define GH_TOPO_PIN_SPEAKER           1u
#define GH_TOPO_PIN_MIC               2u
#define GH_TOPO_PIN_CAPTURE_BRIDGE    3u

/* Topology node IDs */
#define GH_TOPO_NODE_VOLUME           0u
#define GH_TOPO_NODE_MUTE             1u

typedef struct _GH_AUDIO_STREAM {
	KSPIN_LOCK Lock;
	BOOLEAN    IsCapture;
	KSSTATE    State;
	BOOLEAN    HostActive;
	BOOLEAN    PortAllocated;

	/* WaveRT cyclic DMA buffer exposed to WASAPI */
	UCHAR     *CyclicBuf;
	PMDL       CyclicMdl;
	ULONG      BufferBytes;
	ULONG      FrameBytes;
	ULONG      PeriodFrames;
	uint16_t   WireFormat;
	uint16_t   Channels;
	uint32_t   SampleRate;

	/* Position & silence tracking */
	ULONG      NotificationCount;
	uint64_t   LastNotifiedSlot;
	uint64_t   PushedTotalFrames; /* playback: also the position Windows is told */
	ULONG      CyclicCursorBytes;
	ULONGLONG  LastAudioTick100ns;

	/* Playback clock: runs evenly from its anchor, steered by what the host has played */
	BOOLEAN    ClockRuns;
	LONG       ClockTrim;         /* 1/1024 of the rate */
	uint64_t   AnchorFrames;
	ULONGLONG  AnchorQpc;
	uint64_t   HwBaseFrames;
	uint64_t   HostFrames;
	uint64_t   HostStepFrames;
	BOOLEAN    HeldBack;          /* the position waits for an event to be set */

	PKEVENT    NotifyEvent;
} GH_AUDIO_STREAM, *PGH_AUDIO_STREAM;

typedef struct _GH_AUDIO_ADAPTER {
	volatile LONG              RefCount;
	PDEVICE_OBJECT             DeviceObject;
	GHBUS_INTERFACE_STANDARD BusIf;
	BOOLEAN                    BusIfAcquired;
	struct gh_svc_desc       SvcDesc;

	UCHAR                    *SliceVa;
	ULONG64                   SliceLen;
	struct gh_audio_header *Hdr;
	uint32_t                  Capabilities;
	BOOLEAN                   HasCapture;
	volatile LONG             Removing;
	volatile LONG             Epoch;

	/* BAR 4 Playback & Capture rings */
	struct gh_ring_hdr *PbRing;
	UCHAR                *PbData;
	uint32_t              PbCap;
	uint32_t              PbMask;
	ULONG                 PbMsix;
	BOOLEAN               PbMsixRegistered;

	struct gh_ring_hdr *CapRing;
	UCHAR                *CapData;
	uint32_t              CapCap;
	uint32_t              CapMask;
	ULONG                 CapMsix;
	BOOLEAN               CapMsixRegistered;
	BOOLEAN               EpochRegistered;

	/* On-demand 500 ms idle auto-stop watchdog timer */
	KTIMER  IdleTimer;
	KDPC    IdleDpc;
	BOOLEAN IdleTimerArmed;
	ULONG   IdleTimerMs;

	GH_AUDIO_STREAM Playback;
	GH_AUDIO_STREAM Capture;
} GH_AUDIO_ADAPTER, *PGH_AUDIO_ADAPTER;

typedef struct _GH_WAVERT_STREAM {
	IMiniportWaveRTStreamNotification Iface;
	volatile LONG                     RefCount;
	PGH_AUDIO_ADAPTER               Adapter;
	PGH_AUDIO_STREAM                Stream;
	PPORTWAVERTSTREAM                 PortStream;
} GH_WAVERT_STREAM, *PGH_WAVERT_STREAM;

typedef struct _GH_WAVERT_MINIPORT {
	IMiniportWaveRT     Iface;
	volatile LONG       RefCount;
	PGH_AUDIO_ADAPTER Adapter;
	PPORTWAVERT         Port;
} GH_WAVERT_MINIPORT, *PGH_WAVERT_MINIPORT;

typedef struct _GH_TOPO_MINIPORT {
	IMiniportTopology   Iface;
	volatile LONG       RefCount;
	PGH_AUDIO_ADAPTER Adapter;
	PPORTTOPOLOGY       Port;
} GH_TOPO_MINIPORT, *PGH_TOPO_MINIPORT;

#define GH_GUID_INIT_11(l, w1, w2, b0, b1, b2, b3, b4, b5, b6, b7) \
	{ (l), (w1), (w2), { (b0), (b1), (b2), (b3), (b4), (b5), (b6), (b7) } }
#define GH_GUID_INIT(static_guid) GH_GUID_INIT_11(static_guid)

/*
 * In C mode, WDK portcls.h leaves INTERFACE at wdm.h's struct _INTERFACE
 * typedef when expanding DECLARE_INTERFACE_(...), so COM vtable methods
 * take PINTERFACE as their 'This' pointer (ABI-identical pointer in x0).
 */
typedef PINTERFACE GH_COM_THIS;

/* Static KS / KSMEDIA GUID constants for filter, pin, node, and property tables */
static const GUID GhGuidDataFormatAudio = GH_GUID_INIT(STATIC_KSDATAFORMAT_TYPE_AUDIO);
static const GUID GhGuidSubFormatPcm = GH_GUID_INIT(STATIC_KSDATAFORMAT_SUBTYPE_PCM);
static const GUID GhGuidSubFormatFloat = GH_GUID_INIT(STATIC_KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
static const GUID GhGuidSpecifierWaveFormatEx = GH_GUID_INIT(STATIC_KSDATAFORMAT_SPECIFIER_WAVEFORMATEX);
static const GUID GhGuidCategoryAudio = GH_GUID_INIT(STATIC_KSCATEGORY_AUDIO);
static const GUID GhGuidNodeDac = GH_GUID_INIT(STATIC_KSNODETYPE_DAC);
static const GUID GhGuidNodeAdc = GH_GUID_INIT(STATIC_KSNODETYPE_ADC);
static const GUID GhGuidNodeVolume = GH_GUID_INIT(STATIC_KSNODETYPE_VOLUME);
static const GUID GhGuidNodeMute = GH_GUID_INIT(STATIC_KSNODETYPE_MUTE);
static const GUID GhGuidNodeSpeaker = GH_GUID_INIT(STATIC_KSNODETYPE_SPEAKER);
static const GUID GhGuidNodeMicrophone = GH_GUID_INIT(STATIC_KSNODETYPE_MICROPHONE);
static const GUID GhGuidPropSetAudio = GH_GUID_INIT(STATIC_KSPROPSETID_Audio);
static const GUID GhGuidPropTypeGeneral = GH_GUID_INIT(STATIC_KSPROPTYPESETID_General);

/* Forward declarations */
NTSTATUS NTAPI DriverEntry(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PUNICODE_STRING RegistryPath);

static NTSTATUS NTAPI GhAudioAddDevice(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PDEVICE_OBJECT PhysicalDeviceObject);

static NTSTATUS NTAPI GhAudioStartDevice(
	_In_ PDEVICE_OBJECT DeviceObject,
	_In_ PIRP Irp,
	_In_ PRESOURCELIST ResourceList);

VOID GhAudioCleanupAdapter(_In_ PGH_AUDIO_ADAPTER Adapter);

static VOID GhAudioAdapterAddRef(_In_ PGH_AUDIO_ADAPTER Adapter)
{
	InterlockedIncrement(&Adapter->RefCount);
}

static VOID GhAudioAdapterRelease(_In_ PGH_AUDIO_ADAPTER Adapter)
{
	if (InterlockedDecrement(&Adapter->RefCount) == 0)
		GhAudioCleanupAdapter(Adapter);
}

/* ------------------------------------------------------------------------
 * Query Parent Bus Interface via IRP_MN_QUERY_INTERFACE (PortCls WDM)
 * ------------------------------------------------------------------------ */

static NTSTATUS NTAPI GhAudioIrpSyncCompletion(
	_In_ PDEVICE_OBJECT DeviceObject,
	_In_ PIRP Irp,
	_In_opt_ PVOID Context)
{
	UNREFERENCED_PARAMETER(DeviceObject);
	UNREFERENCED_PARAMETER(Irp);

	if (Context)
		KeSetEvent((PKEVENT)Context, IO_NO_INCREMENT, FALSE);
	return STATUS_MORE_PROCESSING_REQUIRED;
}

static NTSTATUS GhAudioQueryBusInterface(PDEVICE_OBJECT DeviceObject,
					   PGHBUS_INTERFACE_STANDARD OutIf)
{
	PDEVICE_OBJECT topDev = IoGetAttachedDeviceReference(DeviceObject);
	KEVENT event;
	PIRP irp;
	PIO_STACK_LOCATION irpSp;
	NTSTATUS status;

	if (!topDev)
		return STATUS_NO_SUCH_DEVICE;

	KeInitializeEvent(&event, NotificationEvent, FALSE);
	RtlZeroMemory(OutIf, sizeof(*OutIf));

	irp = IoAllocateIrp(topDev->StackSize, FALSE);
	if (!irp) {
		ObDereferenceObject(topDev);
		return STATUS_INSUFFICIENT_RESOURCES;
	}

	irp->IoStatus.Status = STATUS_NOT_SUPPORTED;
	irp->IoStatus.Information = 0;

	irpSp = IoGetNextIrpStackLocation(irp);
	irpSp->MajorFunction = IRP_MJ_PNP;
	irpSp->MinorFunction = IRP_MN_QUERY_INTERFACE;
	irpSp->Parameters.QueryInterface.InterfaceType = &GUID_GHBUS_INTERFACE_STANDARD;
	irpSp->Parameters.QueryInterface.Size = sizeof(*OutIf);
	irpSp->Parameters.QueryInterface.Version = GHBUS_INTERFACE_VERSION;
	irpSp->Parameters.QueryInterface.Interface = (PINTERFACE)OutIf;
	irpSp->Parameters.QueryInterface.InterfaceSpecificData = NULL;

	IoSetCompletionRoutine(irp, GhAudioIrpSyncCompletion, &event, TRUE, TRUE, TRUE);

	status = IoCallDriver(topDev, irp);
	if (status == STATUS_PENDING) {
		(void)KeWaitForSingleObject(&event, Executive, KernelMode, FALSE, NULL);
		status = irp->IoStatus.Status;
	}

	IoFreeIrp(irp);
	ObDereferenceObject(topDev);
	return status;
}

#include "gh_audio_wave_rings.h"
#include "gh_audio_wave_stream.h"
#include "gh_audio_wave_miniport.h"

/* ------------------------------------------------------------------------
 * PortCls Adapter Lifecycle (DriverEntry / AddDevice / StartDevice)
 * ------------------------------------------------------------------------ */

static NTSTATUS NTAPI GhAudioStartDevice(
	_In_ PDEVICE_OBJECT DeviceObject,
	_In_ PIRP Irp,
	_In_ PRESOURCELIST ResourceList)
{
	PGH_AUDIO_ADAPTER adapter;
	PGH_WAVERT_MINIPORT waveMp = NULL;
	PGH_TOPO_MINIPORT topoMp = NULL;
	PPORT wavePort = NULL;
	PPORT topoPort = NULL;
	ULONG64 sliceOff;
	ULONG64 sliceLen;
	uint32_t magic;
	uint32_t version;
	uint32_t pbOff;
	uint32_t pbCap;
	NTSTATUS status;

	adapter = (PGH_AUDIO_ADAPTER)ExAllocatePool2(
		POOL_FLAG_NON_PAGED, sizeof(*adapter), GHBUS_POOL_TAG_AUDIO);
	if (!adapter)
		return STATUS_INSUFFICIENT_RESOURCES;

	RtlZeroMemory(adapter, sizeof(*adapter));
	adapter->RefCount = 1;
	adapter->DeviceObject = DeviceObject;
	KeInitializeSpinLock(&adapter->Playback.Lock);
	KeInitializeSpinLock(&adapter->Capture.Lock);
	adapter->Playback.IsCapture = FALSE;
	adapter->Capture.IsCapture = TRUE;
	KeInitializeTimer(&adapter->IdleTimer);
	KeInitializeDpc(&adapter->IdleDpc, GhAudioIdleTimerDpc, adapter);

	status = GhAudioQueryBusInterface(DeviceObject, &adapter->BusIf);
	if (!NT_SUCCESS(status))
		goto err_release;
	adapter->BusIfAcquired = TRUE;

	status = adapter->BusIf.GetServiceDesc(adapter->BusIf.InterfaceHeader.Context,
					       GH_BUS_SVC_AUDIO, &adapter->SvcDesc);
	if (!NT_SUCCESS(status))
		goto err_release;

	sliceOff = (adapter->SvcDesc.shm_size >= GH_BUS_BAR4_AUDIO_SIZE)
			   ? adapter->SvcDesc.shm_offset : GH_BUS_BAR4_AUDIO_OFFSET;
	sliceLen = (adapter->SvcDesc.shm_size >= GH_BUS_BAR4_AUDIO_SIZE)
			   ? adapter->SvcDesc.shm_size : GH_BUS_BAR4_AUDIO_SIZE;

	adapter->SliceVa = (UCHAR *)adapter->BusIf.GetBar4Va(
		adapter->BusIf.InterfaceHeader.Context, sliceOff, sliceLen);
	if (!adapter->SliceVa) {
		status = STATUS_NO_SUCH_DEVICE;
		goto err_release;
	}
	adapter->SliceLen = sliceLen;
	adapter->Hdr = (struct gh_audio_header *)adapter->SliceVa;

	magic = GhLoadAcquire32(&adapter->Hdr->magic);
	version = GhReadOnce32(&adapter->Hdr->version);
	if (magic != GH_AUDIO_MAGIC || version != GH_AUDIO_VERSION) {
		status = STATUS_DEVICE_DATA_ERROR;
		goto err_release;
	}

	adapter->Capabilities = GhReadOnce32(&adapter->Hdr->capabilities);
	adapter->HasCapture = ((adapter->Capabilities & GH_AUDIO_CAP_CAPTURE) != 0u)
				      ? TRUE : FALSE;

	pbOff = GhReadOnce32(&adapter->Hdr->playback_ring_off);
	pbCap = GhReadOnce32(&adapter->Hdr->playback_ring_cap);
	status = GhAudioBindRing(adapter->SliceVa, sliceLen, pbOff, pbCap,
				   &adapter->PbRing, &adapter->PbData,
				   &adapter->PbCap, &adapter->PbMask);
	if (!NT_SUCCESS(status))
		goto err_release;

	if (adapter->HasCapture) {
		uint32_t capOff = GhReadOnce32(&adapter->Hdr->capture_ring_off);
		uint32_t capCap = GhReadOnce32(&adapter->Hdr->capture_ring_cap);

		if (!NT_SUCCESS(GhAudioBindRing(adapter->SliceVa, sliceLen,
						  capOff, capCap,
						  &adapter->CapRing, &adapter->CapData,
						  &adapter->CapCap, &adapter->CapMask))) {
			adapter->HasCapture = FALSE;
		}
	}

	adapter->PbMsix = (adapter->SvcDesc.msix_count >= 1u)
				  ? (ULONG)adapter->SvcDesc.msix_base
				  : GH_BUS_MSIX_AUDIO_PLAYBACK;
	status = adapter->BusIf.RegisterMsixHandler(
		adapter->BusIf.InterfaceHeader.Context,
		adapter->PbMsix, NULL, GhAudioPbMsixDpc, adapter);
	if (!NT_SUCCESS(status))
		goto err_release;
	adapter->PbMsixRegistered = TRUE;

	if (adapter->HasCapture) {
		adapter->CapMsix = (adapter->SvcDesc.msix_count >= 2u)
					   ? ((ULONG)adapter->SvcDesc.msix_base + 1u)
					   : GH_BUS_MSIX_AUDIO_CAPTURE;
		status = adapter->BusIf.RegisterMsixHandler(
			adapter->BusIf.InterfaceHeader.Context,
			adapter->CapMsix, NULL, GhAudioCapMsixDpc, adapter);
		if (!NT_SUCCESS(status))
			goto err_release;
		adapter->CapMsixRegistered = TRUE;
	}

	status = adapter->BusIf.RegisterEpochCallback(
		adapter->BusIf.InterfaceHeader.Context,
		GH_BUS_SVC_AUDIO, GhAudioOnEpoch, adapter);
	if (!NT_SUCCESS(status))
		goto err_release;
	adapter->EpochRegistered = TRUE;

	/* Create WaveRT port + miniport COM pair */
	waveMp = (PGH_WAVERT_MINIPORT)ExAllocatePool2(
		POOL_FLAG_NON_PAGED, sizeof(*waveMp), GHBUS_POOL_TAG_AUDIO);
	if (!waveMp) {
		status = STATUS_INSUFFICIENT_RESOURCES;
		goto err_release;
	}
	RtlZeroMemory(waveMp, sizeof(*waveMp));
	waveMp->Iface.lpVtbl = &GhWaveMiniportVtbl;
	waveMp->RefCount = 1;
	waveMp->Adapter = adapter;
	GhAudioAdapterAddRef(adapter);

	status = PcNewPort(&wavePort, &CLSID_PortWaveRT);
	if (!NT_SUCCESS(status))
		goto err_release;

	status = wavePort->lpVtbl->Init(
		(GH_COM_THIS)wavePort, DeviceObject, Irp, (PUNKNOWN)&waveMp->Iface,
		NULL, ResourceList);
	if (!NT_SUCCESS(status))
		goto err_release;

	/* Create Topology port + miniport COM pair */
	topoMp = (PGH_TOPO_MINIPORT)ExAllocatePool2(
		POOL_FLAG_NON_PAGED, sizeof(*topoMp), GHBUS_POOL_TAG_AUDIO);
	if (!topoMp) {
		status = STATUS_INSUFFICIENT_RESOURCES;
		goto err_release;
	}
	RtlZeroMemory(topoMp, sizeof(*topoMp));
	topoMp->Iface.lpVtbl = &GhTopoMiniportVtbl;
	topoMp->RefCount = 1;
	topoMp->Adapter = adapter;
	GhAudioAdapterAddRef(adapter);

	status = PcNewPort(&topoPort, &CLSID_PortTopology);
	if (!NT_SUCCESS(status))
		goto err_release;

	status = topoPort->lpVtbl->Init(
		(GH_COM_THIS)topoPort, DeviceObject, Irp, (PUNKNOWN)&topoMp->Iface,
		NULL, ResourceList);
	if (!NT_SUCCESS(status))
		goto err_release;

	/* Register WaveRT & Topology subdevices and physical bridge connections */
	status = PcRegisterSubdevice(DeviceObject, L"GhWaveRT", (PUNKNOWN)wavePort);
	if (!NT_SUCCESS(status))
		goto err_release;

	status = PcRegisterSubdevice(DeviceObject, L"GhTopology", (PUNKNOWN)topoPort);
	if (!NT_SUCCESS(status))
		goto err_release;

	status = PcRegisterPhysicalConnection(
		DeviceObject,
		(PUNKNOWN)wavePort, GH_WAVE_PIN_RENDER_BRIDGE,
		(PUNKNOWN)topoPort, GH_TOPO_PIN_RENDER_BRIDGE);
	if (!NT_SUCCESS(status))
		goto err_release;

	if (adapter->HasCapture) {
		status = PcRegisterPhysicalConnection(
			DeviceObject,
			(PUNKNOWN)topoPort, GH_TOPO_PIN_CAPTURE_BRIDGE,
			(PUNKNOWN)wavePort, GH_WAVE_PIN_CAPTURE_BRIDGE);
		if (!NT_SUCCESS(status))
			goto err_release;
	}

	DbgPrint("ghaudio: ready (%u Hz %uch, pb_ring=%uK, capture=%s, msix=%u, idle_stop=%ums)\n",
		 (unsigned int)GhReadOnce32(&adapter->Hdr->playback_rate),
		 (unsigned int)adapter->Hdr->playback_channels,
		 (unsigned int)(adapter->PbCap >> 10),
		 adapter->HasCapture ? "on" : "off",
		 (unsigned int)adapter->PbMsix,
		 (unsigned int)GH_AUDIO_IDLE_STOP_MS);

	/* Drop local refs; PortCls holds live refs until IRP_MN_REMOVE_DEVICE */
	topoPort->lpVtbl->Release((GH_COM_THIS)topoPort);
	wavePort->lpVtbl->Release((GH_COM_THIS)wavePort);
	topoMp->Iface.lpVtbl->Release((GH_COM_THIS)&topoMp->Iface);
	waveMp->Iface.lpVtbl->Release((GH_COM_THIS)&waveMp->Iface);
	GhAudioAdapterRelease(adapter);
	return STATUS_SUCCESS;

err_release:
	if (topoPort)
		topoPort->lpVtbl->Release((GH_COM_THIS)topoPort);
	if (wavePort)
		wavePort->lpVtbl->Release((GH_COM_THIS)wavePort);
	if (topoMp)
		topoMp->Iface.lpVtbl->Release((GH_COM_THIS)&topoMp->Iface);
	if (waveMp)
		waveMp->Iface.lpVtbl->Release((GH_COM_THIS)&waveMp->Iface);
	GhAudioAdapterRelease(adapter);
	return status;
}

static NTSTATUS NTAPI GhAudioAddDevice(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PDEVICE_OBJECT PhysicalDeviceObject)
{
	return PcAddAdapterDevice(DriverObject,
				  PhysicalDeviceObject,
				  GhAudioStartDevice,
				  2u, /* WaveRT + Topology subdevices */
				  0u);
}

NTSTATUS NTAPI DriverEntry(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PUNICODE_STRING RegistryPath)
{
	return PcInitializeAdapterDriver(DriverObject,
					 RegistryPath,
					 GhAudioAddDevice);
}
