/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Guesthouse-Bus v1.0 Windows 11 ARM64 NetAdapterCx / NDIS 6.80 multi-queue
 * network adapter driver (ghnet.sys, binding to child PDO GHBUS\NET).
 *
 * Maps the 16 MiB Normal Write-Back BAR 4 Net slice (GH_BUS_BAR4_NET_OFFSET):
 *   - Page 0 (+0x0000): struct gh_net_header (MAC, MTU up to 32768+, features,
 *     link state, active queue count 2..4, TX/RX ring and circular arena offsets)
 *   - TX queues 0..N-1: Doorbell Page 5 queues 0..3, MSI-X 20..23
 *   - RX queues 0..N-1: Doorbell Page 5 queues 4..7, MSI-X 16..19
 *
 * Features:
 *   - Multi-queue lock-free SPSC packet rings + 64 B aligned circular arenas
 *   - TX doorbell batching (GH_NET_TX_KICK_BATCH = 16) + Dekker wakeup
 *   - MSI-X RX DPC coalescing (GH_IRQ_FIRED / GH_IRQ_ARMED handshake)
 *   - Checksum offload (IPv4/IPv6 TCP/UDP) and TSOv4/TSOv6 GSO offload
 */

#include <initguid.h>
#include "ghbus.h"
#include <netadaptercx.h>
#include <net/virtualaddress.h>
#include <net/checksum.h>
#include <net/gso.h>

#define GH_NET_ETH_HLEN        14u
#define GH_NET_TX_KICK_BATCH   16u
#define GH_NET_LINK_SPEED_10G  10000000000ULL

typedef struct _GH_NET_ADAPTER_CONTEXT GH_NET_ADAPTER_CONTEXT, *PGH_NET_ADAPTER_CONTEXT;

typedef struct _GH_NET_TX_QUEUE {
	PGH_NET_ADAPTER_CONTEXT Adapter;
	NETPACKETQUEUE            NetQueue;
	const NET_RING_COLLECTION *Rings;
	NET_EXTENSION             VaExt;
	NET_EXTENSION             ChecksumExt;
	NET_EXTENSION             GsoExt;

	uint32_t                   QueueIdx;
	struct gh_ring_hdr      *Hdr;
	struct gh_net_ring_ctrl *Ctrl;
	struct gh_net_desc      *Descs;
	UCHAR                     *Arena;
	uint32_t                   ArenaSize;
	uint32_t                   RingEntries;
	uint32_t                   RingMask;

	uint64_t Head;
	uint32_t ArenaHead;
	uint32_t Epoch;
	uint32_t PendingKick;

	ULONG   MsixVector;
	BOOLEAN MsixRegistered;

	volatile LONG64 Packets;
	volatile LONG64 Bytes;
	volatile LONG64 Drops;
} GH_NET_TX_QUEUE, *PGH_NET_TX_QUEUE;

typedef struct _GH_NET_RX_QUEUE {
	PGH_NET_ADAPTER_CONTEXT Adapter;
	NETPACKETQUEUE            NetQueue;
	const NET_RING_COLLECTION *Rings;
	NET_EXTENSION             VaExt;
	NET_EXTENSION             ChecksumExt;

	uint32_t                     QueueIdx;
	struct gh_ring_hdr        *Hdr;
	struct gh_net_ring_ctrl   *Ctrl;
	const struct gh_net_desc  *Descs;
	const UCHAR                 *Arena;
	uint32_t                     ArenaSize;
	uint32_t                     RingEntries;
	uint32_t                     RingMask;

	uint64_t Tail;
	uint32_t ArenaTail;
	uint32_t Epoch;

	ULONG   MsixVector;
	BOOLEAN MsixRegistered;

	volatile LONG64 Packets;
	volatile LONG64 Bytes;
	volatile LONG64 Drops;
} GH_NET_RX_QUEUE, *PGH_NET_RX_QUEUE;

typedef struct _GH_NET_QUEUE_REF {
	PGH_NET_TX_QUEUE Tx;
	PGH_NET_RX_QUEUE Rx;
} GH_NET_QUEUE_REF, *PGH_NET_QUEUE_REF;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(GH_NET_QUEUE_REF, GhNetGetQueueRef)

struct _GH_NET_ADAPTER_CONTEXT {
	WDFDEVICE                  Device;
	NETADAPTER                 NetAdapter;
	GHBUS_INTERFACE_STANDARD BusIf;
	BOOLEAN                    BusIfAcquired;
	BOOLEAN                    EpochRegistered;
	BOOLEAN                    AdapterStarted;
	struct gh_svc_desc       SvcDesc;

	UCHAR                  *SliceVa;
	struct gh_net_header *Hdr;
	uint32_t                Features;
	uint32_t                Mtu;
	uint16_t                NumQueues;
	uint16_t                RingEntries;
	uint32_t                TxArenaSize;
	uint32_t                RxArenaSize;
	UCHAR                   MacAddr[6];

	/* Active NetAdapterCx offload states updated by OS callbacks */
	BOOLEAN TxCsumIpv4Enabled;
	BOOLEAN TxCsumTcpEnabled;
	BOOLEAN TxCsumUdpEnabled;
	BOOLEAN RxCsumIpv4Enabled;
	BOOLEAN RxCsumTcpEnabled;
	BOOLEAN RxCsumUdpEnabled;
	BOOLEAN GsoV4Enabled;
	BOOLEAN GsoV6Enabled;

	GH_NET_TX_QUEUE TxQueues[GH_NET_MAX_QUEUES];
	GH_NET_RX_QUEUE RxQueues[GH_NET_MAX_QUEUES];
};

typedef struct _GH_NET_ADAPTER_REF {
	PGH_NET_ADAPTER_CONTEXT Adapter;
} GH_NET_ADAPTER_REF, *PGH_NET_ADAPTER_REF;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(GH_NET_ADAPTER_CONTEXT, GhNetGetDeviceContext)
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(GH_NET_ADAPTER_REF, GhNetGetAdapterRef)

/* ------------------------------------------------------------------------
 * Circular Packet Arena Allocator (exact mirror of host net/ring.rs)
 * ------------------------------------------------------------------------ */

static BOOLEAN GhNetAllocArena(uint32_t ArenaHead,
				 uint32_t ArenaTail,
				 uint32_t ArenaSize,
				 uint32_t AlignedLen,
				 uint32_t *OutOff,
				 uint32_t *OutNext,
				 BOOLEAN *OutWrapped)
{
	if (AlignedLen == 0u || AlignedLen >= ArenaSize ||
	    ArenaHead >= ArenaSize || ArenaTail >= ArenaSize) {
		return FALSE;
	}

	if (ArenaHead >= ArenaTail) {
		uint32_t end = ArenaHead + AlignedLen;

		if (end < ArenaSize) {
			*OutOff = ArenaHead;
			*OutNext = end;
			*OutWrapped = FALSE;
			return TRUE;
		}
		if (end == ArenaSize && ArenaTail > 0u) {
			*OutOff = ArenaHead;
			*OutNext = 0u;
			*OutWrapped = FALSE;
			return TRUE;
		}
		if (AlignedLen < ArenaTail) {
			*OutOff = 0u;
			*OutNext = AlignedLen;
			*OutWrapped = TRUE;
			return TRUE;
		}
		return FALSE;
	}

	if (ArenaHead + AlignedLen < ArenaTail) {
		*OutOff = ArenaHead;
		*OutNext = ArenaHead + AlignedLen;
		*OutWrapped = FALSE;
		return TRUE;
	}
	return FALSE;
}

static BOOLEAN GhNetIsValidMac(const UCHAR Mac[6])
{
	ULONG i;
	UCHAR allZero = 0u;

	if ((Mac[0] & 0x01u) != 0u) /* multicast/broadcast */
		return FALSE;
	for (i = 0; i < 6u; i++)
		allZero |= Mac[i];
	return (allZero != 0u) ? TRUE : FALSE;
}

static VOID GhNetKickTx(PGH_NET_TX_QUEUE Txq)
{
	PGH_NET_ADAPTER_CONTEXT adapter = Txq->Adapter;

	Txq->PendingKick = 0u;
	GhMb();
	if (GhReadOnce32(&Txq->Hdr->cons_sleeping) != 0u) {
		adapter->BusIf.RingDoorbell(adapter->BusIf.InterfaceHeader.Context,
					    GH_BUS_SVC_NET,
					    gh_net_tx_queue(Txq->QueueIdx),
					    (ULONG)Txq->Head);
		GhWriteOnce64(&Txq->Hdr->prod_kicks,
				GhReadOnce64(&Txq->Hdr->prod_kicks) + 1ULL);
	}
}

static BOOLEAN GhNetTxTryReserve(PGH_NET_TX_QUEUE Txq,
				   uint32_t AlignedLen,
				   uint32_t *OutOff,
				   uint32_t *OutNext,
				   BOOLEAN *OutWrapped)
{
	uint64_t tail = GhLoadAcquire64(&Txq->Hdr->tail);
	uint32_t arenaTail;

	if ((Txq->Head - tail) >= (uint64_t)Txq->RingEntries)
		return FALSE;

	arenaTail = GhLoadAcquire32(&Txq->Ctrl->arena_tail);
	return GhNetAllocArena(Txq->ArenaHead, arenaTail, Txq->ArenaSize,
				 AlignedLen, OutOff, OutNext, OutWrapped);
}

/* ------------------------------------------------------------------------
 * MSI-X Interrupt DPCs (RX Vectors 16..19, TX Vectors 20..23) & Epoch
 * ------------------------------------------------------------------------ */

static VOID NTAPI GhNetRxMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PGH_NET_RX_QUEUE rxq = (PGH_NET_RX_QUEUE)Context;

	UNREFERENCED_PARAMETER(Vector);

	if (!rxq || !rxq->Hdr || !rxq->NetQueue)
		return;

	/* Suppress further RX MSI-X until NetAdapterCx drains and re-arms */
	GhStoreRelease32(&rxq->Hdr->irq_state, GH_IRQ_FIRED);
	NetRxQueueNotifyMoreReceivedPacketsAvailable(rxq->NetQueue);
}

static VOID NTAPI GhNetTxMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PGH_NET_TX_QUEUE txq = (PGH_NET_TX_QUEUE)Context;

	UNREFERENCED_PARAMETER(Vector);

	if (!txq || !txq->Hdr || !txq->NetQueue)
		return;

	GhWriteOnce32(&txq->Hdr->prod_sleeping, 0u);
	NetTxQueueNotifyMoreCompletedPacketsAvailable(txq->NetQueue);
}

static VOID GhNetPublishLinkState(PGH_NET_ADAPTER_CONTEXT Adapter)
{
	NET_ADAPTER_LINK_STATE linkState;
	BOOLEAN linkUp;

	if (!Adapter->NetAdapter || !Adapter->Hdr)
		return;

	linkUp = ((GhReadOnce32(&Adapter->Hdr->link_state) & GH_NET_LINK_UP) != 0u)
			 ? TRUE : FALSE;

	NET_ADAPTER_LINK_STATE_INIT(
		&linkState,
		linkUp ? GH_NET_LINK_SPEED_10G : 0ULL,
		linkUp ? MediaConnectStateConnected : MediaConnectStateDisconnected,
		linkUp ? MediaDuplexStateFull : MediaDuplexStateUnknown,
		NetAdapterPauseFunctionTypeUnsupported,
		NetAdapterAutoNegotiationFlagNone);

	NetAdapterSetLinkState(Adapter->NetAdapter, &linkState);
}

static VOID NTAPI GhNetOnEpoch(_In_ PVOID Context, _In_ ULONG NewEpoch)
{
	PGH_NET_ADAPTER_CONTEXT adapter = (PGH_NET_ADAPTER_CONTEXT)Context;
	uint16_t q;

	UNREFERENCED_PARAMETER(NewEpoch);

	GhNetPublishLinkState(adapter);

	for (q = 0; q < adapter->NumQueues; q++) {
		if (adapter->TxQueues[q].NetQueue) {
			NetTxQueueNotifyMoreCompletedPacketsAvailable(
				adapter->TxQueues[q].NetQueue);
		}
		if (adapter->RxQueues[q].NetQueue && adapter->RxQueues[q].Hdr) {
			GhStoreRelease32(&adapter->RxQueues[q].Hdr->irq_state,
					   GH_IRQ_FIRED);
			NetRxQueueNotifyMoreReceivedPacketsAvailable(
				adapter->RxQueues[q].NetQueue);
		}
	}
}

#include "gh_net_ndis_datapath.h"

/* ------------------------------------------------------------------------
 * Header Validation & KMDF / NetAdapterCx Hardware Lifecycle
 * ------------------------------------------------------------------------ */

static NTSTATUS GhNetValidateHeader(const struct gh_net_header *Hdr,
				      uint16_t *OutQueues,
				      uint16_t *OutEntries,
				      uint32_t *OutTxArena,
				      uint32_t *OutRxArena)
{
	uint32_t magic = GhLoadAcquire32(&Hdr->magic);
	uint32_t version = GhReadOnce32(&Hdr->version);
	uint16_t nq = Hdr->num_queues;
	uint16_t entries = Hdr->ring_entries;
	uint32_t txSize = GhReadOnce32(&Hdr->tx_arena_size);
	uint32_t rxSize = GhReadOnce32(&Hdr->rx_arena_size);
	uint16_t q;

	if (magic != GH_NET_MAGIC || version != GH_NET_VERSION)
		return STATUS_DEVICE_DATA_ERROR;

	if (nq == 0u || nq > GH_NET_MAX_QUEUES ||
	    entries < 2u || entries > GH_NET_RING_ENTRIES ||
	    !GhIsPowerOfTwo(entries) ||
	    txSize < GH_NET_ARENA_ALIGN ||
	    rxSize < GH_NET_ARENA_ALIGN ||
	    (txSize & (GH_NET_ARENA_ALIGN - 1u)) != 0u ||
	    (rxSize & (GH_NET_ARENA_ALIGN - 1u)) != 0u) {
		return STATUS_DEVICE_DATA_ERROR;
	}

	for (q = 0; q < nq; q++) {
		uint32_t txR = GhReadOnce32(&Hdr->tx_ring_off[q]);
		uint32_t rxR = GhReadOnce32(&Hdr->rx_ring_off[q]);
		uint32_t txA = GhReadOnce32(&Hdr->tx_arena_off[q]);
		uint32_t rxA = GhReadOnce32(&Hdr->rx_arena_off[q]);

		if ((uint64_t)txR + GH_NET_RING_REGION_SIZE > GH_BUS_BAR4_NET_SIZE ||
		    (uint64_t)rxR + GH_NET_RING_REGION_SIZE > GH_BUS_BAR4_NET_SIZE ||
		    (uint64_t)txA + txSize > GH_BUS_BAR4_NET_SIZE ||
		    (uint64_t)rxA + rxSize > GH_BUS_BAR4_NET_SIZE ||
		    txR < GH_BUS_PAGE_SIZE || rxR < GH_BUS_PAGE_SIZE) {
			return STATUS_DEVICE_DATA_ERROR;
		}
	}

	*OutQueues = nq;
	*OutEntries = entries;
	*OutTxArena = txSize;
	*OutRxArena = rxSize;
	return STATUS_SUCCESS;
}

static NTSTATUS NTAPI GhNetEvtDevicePrepareHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesRaw,
	_In_ WDFCMRESLIST ResourcesTranslated)
{
	PGH_NET_ADAPTER_CONTEXT ctx = GhNetGetDeviceContext(Device);
	NET_ADAPTER_LINK_LAYER_CAPABILITIES linkCaps;
	NET_ADAPTER_LINK_LAYER_ADDRESS linkAddr;
	NET_ADAPTER_TX_CAPABILITIES txCaps;
	NET_ADAPTER_RX_CAPABILITIES rxCaps;
	ULONG rxMsixBase;
	ULONG txMsixBase;
	uint16_t q;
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
					   GH_BUS_SVC_NET, &ctx->SvcDesc);
	if (!NT_SUCCESS(status))
		return status;

	ctx->SliceVa = (UCHAR *)ctx->BusIf.GetBar4Va(
		ctx->BusIf.InterfaceHeader.Context,
		GH_BUS_BAR4_NET_OFFSET,
		GH_BUS_BAR4_NET_SIZE);
	if (!ctx->SliceVa)
		return STATUS_NO_SUCH_DEVICE;

	ctx->Hdr = (struct gh_net_header *)(ctx->SliceVa + GH_NET_HDR_OFF);
	status = GhNetValidateHeader(ctx->Hdr, &ctx->NumQueues, &ctx->RingEntries,
				       &ctx->TxArenaSize, &ctx->RxArenaSize);
	if (!NT_SUCCESS(status))
		return status;

	ctx->Features = GhReadOnce32(&ctx->Hdr->features);
	ctx->Mtu = GhReadOnce32(&ctx->Hdr->mtu);
	if (ctx->Mtu < GH_NET_MIN_MTU || ctx->Mtu > (GH_NET_MAX_MTU - GH_NET_ETH_HLEN))
		ctx->Mtu = GH_NET_DEFAULT_MTU;

	/* MAC address from BAR 4 Net Page 0 header (struct gh_net_header::mac) */
	RtlCopyMemory(ctx->MacAddr, ctx->Hdr->mac, sizeof(ctx->MacAddr));
	if (!GhNetIsValidMac(ctx->MacAddr)) {
		ctx->MacAddr[0] = 0x52u;
		ctx->MacAddr[1] = 0x54u;
		ctx->MacAddr[2] = 0x00u;
		ctx->MacAddr[3] = 0x4Bu;
		ctx->MacAddr[4] = 0x42u;
		ctx->MacAddr[5] = 0x01u;
	}

	rxMsixBase = (ctx->SvcDesc.msix_count >= GH_BUS_MSIX_NET_COUNT) ?
		     (ULONG)ctx->SvcDesc.msix_base : GH_BUS_MSIX_NET_RX_BASE;
	txMsixBase = rxMsixBase + GH_BUS_MSIX_NET_RX_COUNT;

	for (q = 0; q < ctx->NumQueues; q++) {
		PGH_NET_TX_QUEUE txq = &ctx->TxQueues[q];
		PGH_NET_RX_QUEUE rxq = &ctx->RxQueues[q];
		uint32_t txROff = GhReadOnce32(&ctx->Hdr->tx_ring_off[q]);
		uint32_t rxROff = GhReadOnce32(&ctx->Hdr->rx_ring_off[q]);
		uint32_t txAOff = GhReadOnce32(&ctx->Hdr->tx_arena_off[q]);
		uint32_t rxAOff = GhReadOnce32(&ctx->Hdr->rx_arena_off[q]);

		txq->Adapter = ctx;
		txq->QueueIdx = q;
		txq->Hdr = (struct gh_ring_hdr *)(ctx->SliceVa + txROff);
		txq->Ctrl = (struct gh_net_ring_ctrl *)(ctx->SliceVa + txROff +
							  GH_NET_RING_CTRL_OFF);
		txq->Descs = (struct gh_net_desc *)(ctx->SliceVa + txROff +
						      GH_NET_RING_DESC_OFF);
		txq->Arena = ctx->SliceVa + txAOff;
		txq->ArenaSize = ctx->TxArenaSize;
		txq->RingEntries = ctx->RingEntries;
		txq->RingMask = ctx->RingEntries - 1u;
		txq->MsixVector = txMsixBase + q;

		rxq->Adapter = ctx;
		rxq->QueueIdx = q;
		rxq->Hdr = (struct gh_ring_hdr *)(ctx->SliceVa + rxROff);
		rxq->Ctrl = (struct gh_net_ring_ctrl *)(ctx->SliceVa + rxROff +
							  GH_NET_RING_CTRL_OFF);
		rxq->Descs = (const struct gh_net_desc *)(ctx->SliceVa + rxROff +
							    GH_NET_RING_DESC_OFF);
		rxq->Arena = ctx->SliceVa + rxAOff;
		rxq->ArenaSize = ctx->RxArenaSize;
		rxq->RingEntries = ctx->RingEntries;
		rxq->RingMask = ctx->RingEntries - 1u;
		rxq->MsixVector = rxMsixBase + q;
	}

	/* Configure NetAdapterCx capabilities (MTU up to 32768, multi-queue, offloads) */
	NET_ADAPTER_LINK_LAYER_CAPABILITIES_INIT(&linkCaps,
						 GH_NET_LINK_SPEED_10G,
						 GH_NET_LINK_SPEED_10G);
	NetAdapterSetLinkLayerCapabilities(ctx->NetAdapter, &linkCaps);
	NetAdapterSetLinkLayerMtuSize(ctx->NetAdapter, ctx->Mtu);

	NET_ADAPTER_LINK_LAYER_ADDRESS_INIT(&linkAddr, sizeof(ctx->MacAddr), ctx->MacAddr);
	NetAdapterSetPermanentLinkLayerAddress(ctx->NetAdapter, &linkAddr);
	NetAdapterSetCurrentLinkLayerAddress(ctx->NetAdapter, &linkAddr);

	NET_ADAPTER_TX_CAPABILITIES_INIT(&txCaps, ctx->NumQueues);
	txCaps.MaximumNumberOfFragments = 32u;
	txCaps.FragmentRingNumberOfElementsHint = ctx->RingEntries;
	txCaps.FragmentBufferAlignment = NET_ADAPTER_FRAGMENT_DEFAULT_ALIGNMENT;

	NET_ADAPTER_RX_CAPABILITIES_INIT_SYSTEM_MANAGED(
		&rxCaps, ctx->Mtu + GH_NET_ETH_HLEN, ctx->NumQueues);
	rxCaps.FragmentRingNumberOfElementsHint = ctx->RingEntries;
	rxCaps.FragmentBufferAlignment = NET_ADAPTER_FRAGMENT_DEFAULT_ALIGNMENT;

	NetAdapterSetDataPathCapabilities(ctx->NetAdapter, &txCaps, &rxCaps);

	if ((ctx->Features & GH_NET_F_CSUM) != 0u) {
		NET_ADAPTER_OFFLOAD_TX_CHECKSUM_CAPABILITIES txCsum;
		NET_ADAPTER_OFFLOAD_RX_CHECKSUM_CAPABILITIES rxCsum;
		NET_ADAPTER_OFFLOAD_LAYER3_FLAGS l3 =
			(NET_ADAPTER_OFFLOAD_LAYER3_FLAGS)(
				NetAdapterOffloadLayer3FlagIPv4NoOptions |
				NetAdapterOffloadLayer3FlagIPv6NoExtensions);
		NET_ADAPTER_OFFLOAD_LAYER4_FLAGS l4 =
			(NET_ADAPTER_OFFLOAD_LAYER4_FLAGS)(
				NetAdapterOffloadLayer4FlagTcpNoOptions |
				NetAdapterOffloadLayer4FlagUdp);

		NET_ADAPTER_OFFLOAD_TX_CHECKSUM_CAPABILITIES_INIT(
			&txCsum, l3, GhNetEvtOffloadSetTxChecksum);
		txCsum.Layer4Flags = l4;
		NetAdapterOffloadSetTxChecksumCapabilities(ctx->NetAdapter, &txCsum);

		NET_ADAPTER_OFFLOAD_RX_CHECKSUM_CAPABILITIES_INIT(
			&rxCsum, GhNetEvtOffloadSetRxChecksum);
		NetAdapterOffloadSetRxChecksumCapabilities(ctx->NetAdapter, &rxCsum);

		if ((ctx->Features & (GH_NET_F_TSO4 | GH_NET_F_TSO6)) != 0u) {
			NET_ADAPTER_OFFLOAD_GSO_CAPABILITIES gsoCaps;
			ULONG gsoL3 = 0u;

			if ((ctx->Features & GH_NET_F_TSO4) != 0u)
				gsoL3 |= (ULONG)NetAdapterOffloadLayer3FlagIPv4NoOptions;
			if ((ctx->Features & GH_NET_F_TSO6) != 0u)
				gsoL3 |= (ULONG)NetAdapterOffloadLayer3FlagIPv6NoExtensions;

			NET_ADAPTER_OFFLOAD_GSO_CAPABILITIES_INIT(
				&gsoCaps,
				(NET_ADAPTER_OFFLOAD_LAYER3_FLAGS)gsoL3,
				NetAdapterOffloadLayer4FlagTcpNoOptions,
				GH_NET_MAX_FRAME_LEN - GH_NET_ETH_HLEN,
				2u,
				GhNetEvtOffloadSetGso);
			NetAdapterOffloadSetGsoCapabilities(ctx->NetAdapter, &gsoCaps);
		}
	}

	status = ctx->BusIf.RegisterEpochCallback(ctx->BusIf.InterfaceHeader.Context,
						  GH_BUS_SVC_NET,
						  GhNetOnEpoch, ctx);
	if (!NT_SUCCESS(status))
		return status;
	ctx->EpochRegistered = TRUE;

	GhNetPublishLinkState(ctx);

	status = NetAdapterStart(ctx->NetAdapter);
	if (!NT_SUCCESS(status)) {
		ctx->BusIf.UnregisterEpochCallback(ctx->BusIf.InterfaceHeader.Context,
						   GH_BUS_SVC_NET);
		ctx->EpochRegistered = FALSE;
		return status;
	}
	ctx->AdapterStarted = TRUE;

	DbgPrint("ghnet: ready mtu=%u queues=%u features=%#x arena=%uK\n",
		 (unsigned int)ctx->Mtu,
		 (unsigned int)ctx->NumQueues,
		 (unsigned int)ctx->Features,
		 (unsigned int)(ctx->TxArenaSize >> 10));
	return STATUS_SUCCESS;
}

static NTSTATUS NTAPI GhNetEvtDeviceReleaseHardware(
	_In_ WDFDEVICE Device,
	_In_ WDFCMRESLIST ResourcesTranslated)
{
	PGH_NET_ADAPTER_CONTEXT ctx = GhNetGetDeviceContext(Device);
	uint16_t q;

	UNREFERENCED_PARAMETER(ResourcesTranslated);

	if (ctx->AdapterStarted && ctx->NetAdapter) {
		NetAdapterStop(ctx->NetAdapter);
		ctx->AdapterStarted = FALSE;
	}

	if (ctx->BusIfAcquired) {
		if (ctx->EpochRegistered) {
			ctx->BusIf.UnregisterEpochCallback(
				ctx->BusIf.InterfaceHeader.Context,
				GH_BUS_SVC_NET);
			ctx->EpochRegistered = FALSE;
		}
		for (q = 0; q < ctx->NumQueues; q++) {
			if (ctx->RxQueues[q].Hdr)
				GhStoreRelease32(&ctx->RxQueues[q].Hdr->irq_state, GH_IRQ_FIRED);
			if (ctx->TxQueues[q].Hdr) {
				GhStoreRelease32(&ctx->TxQueues[q].Hdr->irq_state, GH_IRQ_FIRED);
				GhWriteOnce32(&ctx->TxQueues[q].Hdr->prod_sleeping, 0u);
			}
			GhMb();

			if (ctx->RxQueues[q].MsixRegistered) {
				ctx->BusIf.UnregisterMsixHandler(
					ctx->BusIf.InterfaceHeader.Context,
					ctx->RxQueues[q].MsixVector);
				ctx->RxQueues[q].MsixRegistered = FALSE;
			}
			if (ctx->TxQueues[q].MsixRegistered) {
				ctx->BusIf.UnregisterMsixHandler(
					ctx->BusIf.InterfaceHeader.Context,
					ctx->TxQueues[q].MsixVector);
				ctx->TxQueues[q].MsixRegistered = FALSE;
			}
		}
		KeFlushQueuedDpcs();

		ctx->BusIf.InterfaceHeader.InterfaceDereference(
			ctx->BusIf.InterfaceHeader.Context);
		ctx->BusIfAcquired = FALSE;
	}

	ctx->SliceVa = NULL;
	ctx->Hdr = NULL;
	return STATUS_SUCCESS;
}

static NTSTATUS NTAPI GhNetEvtDeviceAdd(
	_In_ WDFDRIVER Driver,
	_Inout_ PWDFDEVICE_INIT DeviceInit)
{
	WDF_PNPPOWER_EVENT_CALLBACKS pnpCallbacks;
	WDF_OBJECT_ATTRIBUTES attrs;
	WDFDEVICE device;
	PGH_NET_ADAPTER_CONTEXT ctx;
	NETADAPTER_INIT *adapterInit;
	NET_ADAPTER_DATAPATH_CALLBACKS datapathCbs;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(Driver);

	status = NetDeviceInitConfig(DeviceInit);
	if (!NT_SUCCESS(status))
		return status;

	WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpCallbacks);
	pnpCallbacks.EvtDevicePrepareHardware = GhNetEvtDevicePrepareHardware;
	pnpCallbacks.EvtDeviceReleaseHardware = GhNetEvtDeviceReleaseHardware;
	WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpCallbacks);

	WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, GH_NET_ADAPTER_CONTEXT);
	status = WdfDeviceCreate(&DeviceInit, &attrs, &device);
	if (!NT_SUCCESS(status))
		return status;

	ctx = GhNetGetDeviceContext(device);
	RtlZeroMemory(ctx, sizeof(*ctx));
	ctx->Device = device;

	adapterInit = NetAdapterInitAllocate(device);
	if (!adapterInit)
		return STATUS_INSUFFICIENT_RESOURCES;

	NET_ADAPTER_DATAPATH_CALLBACKS_INIT(&datapathCbs,
					    GhNetEvtCreateTxQueue,
					    GhNetEvtCreateRxQueue);
	NetAdapterInitSetDatapathCallbacks(adapterInit, &datapathCbs);

	WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, GH_NET_ADAPTER_REF);
	status = NetAdapterCreate(adapterInit, &attrs, &ctx->NetAdapter);
	NetAdapterInitFree(adapterInit);
	if (!NT_SUCCESS(status))
		return status;

	GhNetGetAdapterRef(ctx->NetAdapter)->Adapter = ctx;
	return STATUS_SUCCESS;
}

NTSTATUS NTAPI DriverEntry(
	_In_ PDRIVER_OBJECT DriverObject,
	_In_ PUNICODE_STRING RegistryPath)
{
	WDF_DRIVER_CONFIG config;

	WDF_DRIVER_CONFIG_INIT(&config, GhNetEvtDeviceAdd);
	config.DriverPoolTag = GHBUS_POOL_TAG_NET;

	return WdfDriverCreate(DriverObject,
			       RegistryPath,
			       WDF_NO_OBJECT_ATTRIBUTES,
			       &config,
			       WDF_NO_HANDLE);
}
