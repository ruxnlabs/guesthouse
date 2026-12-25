/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * Overlapped BAR 4 byte-stream ring I/O, MSI-X DPCs, and KMDF file/queue
 * callbacks for ghstream.sys (included by gh_stream_win.c).
 */

#pragma once

/* ------------------------------------------------------------------------
 * Non-Blocking Ring Read / Write Execution & Pending Request Drainage
 * ------------------------------------------------------------------------ */

static BOOLEAN GhStreamProcessReadRequest(PGH_STREAM_CHANNEL Ch,
					    WDFREQUEST Request,
					    SIZE_T Length,
					    BOOLEAN AllowPark)
{
	PVOID outBuf = NULL;
	SIZE_T outLen = 0;
	NTSTATUS status;
	ULONG_PTR info = 0;
	BOOLEAN completeNow = FALSE;
	BOOLEAN parkNow = FALSE;

	if (Length == 0) {
		WdfRequestCompleteWithInformation(Request, STATUS_SUCCESS, 0);
		return TRUE;
	}

	status = WdfRequestRetrieveOutputBuffer(Request, 1, &outBuf, &outLen);
	if (!NT_SUCCESS(status)) {
		WdfRequestComplete(Request, status);
		return TRUE;
	}
	if (outLen > Length)
		outLen = Length;

	WdfSpinLockAcquire(Ch->IoLock);

	if (InterlockedCompareExchange(&Ch->Disconnected, 0, 0) != 0 ||
	    !Ch->RxHdr || !Ch->TxHdr) {
		status = STATUS_DEVICE_REMOVED;
		completeNow = TRUE;
	} else {
		struct gh_ring_hdr *rxHdr = Ch->RxHdr;
		uint64_t head = GhLoadAcquire64(&rxHdr->head);
		uint64_t tail = GhReadOnce64(&rxHdr->tail);
		uint64_t avail = GhRingAvailable(head, tail);

		if (avail > (uint64_t)Ch->RxSize) {
			GhStoreRelease64(&rxHdr->tail, head);
			status = STATUS_IO_DEVICE_ERROR;
			completeNow = TRUE;
		} else if (avail > 0ULL) {
			SIZE_T toRead = outLen;

			if ((uint64_t)toRead > avail)
				toRead = (SIZE_T)avail;
			if (toRead > GH_STREAM_MAX_CHUNK)
				toRead = GH_STREAM_MAX_CHUNK;

			GhRingByteRead(Ch->RxData, Ch->RxSize, Ch->RxMask,
					 &tail, (UCHAR *)outBuf, toRead);
			GhWriteOnce32(&rxHdr->cons_sleeping, 0u);
			GhStoreRelease64(&rxHdr->tail, tail);
			GhMb();

			if (GhReadOnce32(&rxHdr->prod_sleeping) != 0u)
				GhStreamRingDoorbell(Ch, Ch->Spec->RxDbQueue);

			status = STATUS_SUCCESS;
			info = (ULONG_PTR)toRead;
			completeNow = TRUE;
		} else if (!GhStreamHostConnected(Ch)) {
			GhMb();
			if (GhLoadAcquire64(&rxHdr->head) == tail) {
				status = STATUS_SUCCESS;
				info = 0; /* Clean EOF on host disconnect */
				completeNow = TRUE;
			}
		} else if (AllowPark) {
			GhWriteOnce32(&rxHdr->cons_sleeping, 1u);
			GhStoreRelease32(&rxHdr->irq_state, GH_IRQ_ARMED);
			GhMb();

			if (GhLoadAcquire64(&rxHdr->head) != tail ||
			    !GhStreamHostConnected(Ch)) {
				GhWriteOnce32(&rxHdr->cons_sleeping, 0u);
			} else {
				status = WdfRequestForwardToIoQueue(Request,
								    Ch->PendingReadQueue);
				if (NT_SUCCESS(status)) {
					parkNow = TRUE;
				} else {
					GhWriteOnce32(&rxHdr->cons_sleeping, 0u);
					completeNow = TRUE;
				}
			}
		}
	}

	WdfSpinLockRelease(Ch->IoLock);

	if (completeNow) {
		WdfRequestCompleteWithInformation(Request, status, info);
		return TRUE;
	}
	return parkNow;
}

static BOOLEAN GhStreamProcessWriteRequest(PGH_STREAM_CHANNEL Ch,
					     WDFREQUEST Request,
					     SIZE_T Length,
					     BOOLEAN AllowPark)
{
	PVOID inBuf = NULL;
	SIZE_T inLen = 0;
	NTSTATUS status;
	ULONG_PTR info = 0;
	BOOLEAN completeNow = FALSE;
	BOOLEAN parkNow = FALSE;

	if (Length == 0) {
		WdfRequestCompleteWithInformation(Request, STATUS_SUCCESS, 0);
		return TRUE;
	}

	status = WdfRequestRetrieveInputBuffer(Request, 1, &inBuf, &inLen);
	if (!NT_SUCCESS(status)) {
		WdfRequestComplete(Request, status);
		return TRUE;
	}
	if (inLen > Length)
		inLen = Length;

	WdfSpinLockAcquire(Ch->IoLock);

	if (InterlockedCompareExchange(&Ch->Disconnected, 0, 0) != 0 ||
	    !Ch->TxHdr || !Ch->RxHdr) {
		status = STATUS_DEVICE_REMOVED;
		completeNow = TRUE;
	} else if (!GhStreamHostConnected(Ch)) {
		/* STATUS_PIPE_BROKEN (109) is swallowed as success by .NET async FileStream;
		 * STATUS_PIPE_DISCONNECTED (233) surfaces as IOException for all Win32/.NET callers. */
		status = STATUS_PIPE_DISCONNECTED;
		completeNow = TRUE;
	} else {
		struct gh_ring_hdr *txHdr = Ch->TxHdr;
		uint64_t head = GhReadOnce64(&txHdr->head);
		uint64_t tail = GhLoadAcquire64(&txHdr->tail);
		uint64_t used = head - tail;

		if (used > (uint64_t)Ch->TxSize) {
			status = STATUS_IO_DEVICE_ERROR;
			completeNow = TRUE;
		} else {
			uint64_t freeBytes = (uint64_t)Ch->TxSize - used;

			if (freeBytes > 0ULL) {
				SIZE_T chunk = inLen;

				if ((uint64_t)chunk > freeBytes)
					chunk = (SIZE_T)freeBytes;
				if (chunk > GH_STREAM_MAX_CHUNK)
					chunk = GH_STREAM_MAX_CHUNK;

				GhRingByteWrite(Ch->TxData, Ch->TxSize, Ch->TxMask,
						  &head, (const UCHAR *)inBuf, chunk);

				if (GhReadOnce32(&txHdr->prod_sleeping) != 0u)
					GhWriteOnce32(&txHdr->prod_sleeping, 0u);

				GhStoreRelease64(&txHdr->head, head);
				GhMb();

				if (GhReadOnce32(&txHdr->cons_sleeping) != 0u) {
					GhStreamRingDoorbell(Ch, Ch->Spec->TxDbQueue);
					GhWriteOnce64(&txHdr->prod_kicks,
							GhReadOnce64(&txHdr->prod_kicks) + 1ULL);
				}

				status = STATUS_SUCCESS;
				info = (ULONG_PTR)chunk;
				completeNow = TRUE;
			} else if (AllowPark) {
				GhWriteOnce64(&txHdr->prod_full,
						GhReadOnce64(&txHdr->prod_full) + 1ULL);
				GhWriteOnce32(&txHdr->prod_sleeping, 1u);
				GhStoreRelease32(&txHdr->irq_state, GH_IRQ_ARMED);
				GhMb();

				if ((head - GhLoadAcquire64(&txHdr->tail)) < (uint64_t)Ch->TxSize ||
				    !GhStreamHostConnected(Ch)) {
					GhWriteOnce32(&txHdr->prod_sleeping, 0u);
				} else {
					if (GhReadOnce32(&txHdr->cons_sleeping) != 0u)
						GhStreamRingDoorbell(Ch, Ch->Spec->TxDbQueue);

					status = WdfRequestForwardToIoQueue(
						Request, Ch->PendingWriteQueue);
					if (NT_SUCCESS(status)) {
						parkNow = TRUE;
					} else {
						GhWriteOnce32(&txHdr->prod_sleeping, 0u);
						completeNow = TRUE;
					}
				}
			}
		}
	}

	WdfSpinLockRelease(Ch->IoLock);

	if (completeNow) {
		WdfRequestCompleteWithInformation(Request, status, info);
		return TRUE;
	}
	return parkNow;
}

/*
 * A request is parked under IoLock, after a last look at the ring. Taken
 * without the lock, the queue can still be empty between the two, and the
 * interrupt for the host's last bytes would wake nobody.
 */
static NTSTATUS GhStreamTakeParked(PGH_STREAM_CHANNEL Ch, WDFQUEUE Queue, WDFREQUEST *Request)
{
	NTSTATUS status;

	WdfSpinLockAcquire(Ch->IoLock);
	status = WdfIoQueueRetrieveNextRequest(Queue, Request);
	WdfSpinLockRelease(Ch->IoLock);
	return status;
}

static VOID GhStreamDrainPendingQueues(PGH_STREAM_CHANNEL Ch)
{
	WDFREQUEST req;
	NTSTATUS status;

	/* An epoch can come while the channel's device is made. This queue is the last part of it. */
	if (!Ch->PendingWriteQueue)
		return;

	/* Drain parked overlapped read requests while RX ring has bytes or host closed */
	for (;;) {
		PVOID buf = NULL;
		SIZE_T len = 0;

		if (InterlockedCompareExchange(&Ch->Disconnected, 0, 0) == 0 &&
		    Ch->RxHdr && Ch->TxHdr &&
		    GhLoadAcquire64(&Ch->RxHdr->head) == GhReadOnce64(&Ch->RxHdr->tail) &&
		    GhStreamHostConnected(Ch)) {
			break;
		}

		status = GhStreamTakeParked(Ch, Ch->PendingReadQueue, &req);
		if (!NT_SUCCESS(status))
			break;

		status = WdfRequestRetrieveOutputBuffer(req, 1, &buf, &len);
		if (!NT_SUCCESS(status)) {
			WdfRequestComplete(req, status);
			continue;
		}

		if (!GhStreamProcessReadRequest(Ch, req, len, TRUE)) {
			if (!GhStreamProcessReadRequest(Ch, req, len, TRUE)) {
				WdfRequestCompleteWithInformation(req, STATUS_DEVICE_BUSY, 0);
				break;
			}
		}
	}

	/* Drain parked overlapped write requests while TX ring has space or host closed */
	for (;;) {
		PVOID buf = NULL;
		SIZE_T len = 0;

		if (InterlockedCompareExchange(&Ch->Disconnected, 0, 0) == 0 &&
		    Ch->TxHdr && Ch->RxHdr &&
		    (GhReadOnce64(&Ch->TxHdr->head) - GhLoadAcquire64(&Ch->TxHdr->tail)) >=
			    (uint64_t)Ch->TxSize &&
		    GhStreamHostConnected(Ch)) {
			break;
		}

		status = GhStreamTakeParked(Ch, Ch->PendingWriteQueue, &req);
		if (!NT_SUCCESS(status))
			break;

		status = WdfRequestRetrieveInputBuffer(req, 1, &buf, &len);
		if (!NT_SUCCESS(status)) {
			WdfRequestComplete(req, status);
			continue;
		}

		if (!GhStreamProcessWriteRequest(Ch, req, len, TRUE)) {
			if (!GhStreamProcessWriteRequest(Ch, req, len, TRUE)) {
				WdfRequestCompleteWithInformation(req, STATUS_DEVICE_BUSY, 0);
				break;
			}
		}
	}
}

/* ------------------------------------------------------------------------
 * MSI-X Vector 10..14 DPC & Host Epoch Callbacks
 * ------------------------------------------------------------------------ */

static VOID NTAPI GhStreamMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PGH_STREAM_CHANNEL ch = (PGH_STREAM_CHANNEL)Context;

	UNREFERENCED_PARAMETER(Vector);

	if (ch->RxHdr)
		GhStoreRelease32(&ch->RxHdr->irq_state, GH_IRQ_ARMED);
	if (ch->TxHdr)
		GhStoreRelease32(&ch->TxHdr->irq_state, GH_IRQ_ARMED);
	GhMb();

	GhStreamDrainPendingQueues(ch);
}

static VOID NTAPI GhStreamOnEpoch(_In_ PVOID Context, _In_ ULONG NewEpoch)
{
	PGH_STREAM_DEVICE_CONTEXT devCtx = (PGH_STREAM_DEVICE_CONTEXT)Context;
	ULONG i;

	for (i = 0; i < GH_STREAM_CH_COUNT; i++) {
		PGH_STREAM_CHANNEL ch = &devCtx->Channels[i];

		InterlockedExchange(&ch->Epoch, (LONG)NewEpoch);
		GhStreamDrainPendingQueues(ch);
	}
}

/* ------------------------------------------------------------------------
 * KMDF File & Overlapped I/O Queue Callbacks
 * ------------------------------------------------------------------------ */

static VOID NTAPI GhStreamEvtFileCreate(
	_In_ WDFDEVICE Device,
	_In_ WDFREQUEST Request,
	_In_ WDFFILEOBJECT FileObject)
{
	PGH_STREAM_CTRL_CONTEXT ctrlCtx = GhStreamGetCtrlContext(Device);
	PGH_STREAM_CHANNEL ch = ctrlCtx->Channel;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(FileObject);

	if (InterlockedCompareExchange(&ch->Opened, 1, 0) != 0) {
		WdfRequestComplete(Request, STATUS_DEVICE_BUSY);
		return;
	}

	WdfSpinLockAcquire(ch->IoLock);
	if (InterlockedCompareExchange(&ch->Disconnected, 0, 0) != 0 ||
	    !ch->TxHdr || !ch->RxHdr) {
		status = STATUS_NO_SUCH_DEVICE;
	} else {
		status = GhStreamCheckRings(ch);
		if (NT_SUCCESS(status)) {
			GhStreamSetGuestConnected(ch, 1u);
			GhWriteOnce32(&ch->TxHdr->prod_sleeping, 0u);
			GhWriteOnce32(&ch->RxHdr->cons_sleeping, 0u);
			GhStoreRelease32(&ch->RxHdr->irq_state, GH_IRQ_ARMED);
			GhStoreRelease32(&ch->TxHdr->irq_state, GH_IRQ_ARMED);
			GhMb();
			GhStreamRingDoorbell(ch, ch->Spec->TxDbQueue);
		}
	}
	WdfSpinLockRelease(ch->IoLock);

	if (!NT_SUCCESS(status))
		InterlockedExchange(&ch->Opened, 0);

	WdfRequestComplete(Request, status);
}

static VOID NTAPI GhStreamEvtFileClose(_In_ WDFFILEOBJECT FileObject)
{
	WDFDEVICE device = WdfFileObjectGetDevice(FileObject);
	PGH_STREAM_CTRL_CONTEXT ctrlCtx = GhStreamGetCtrlContext(device);
	PGH_STREAM_CHANNEL ch = ctrlCtx->Channel;

	WdfSpinLockAcquire(ch->IoLock);
	if (InterlockedCompareExchange(&ch->Disconnected, 0, 0) == 0 &&
	    ch->TxHdr && ch->RxHdr) {
		GhWriteOnce32(&ch->TxHdr->prod_sleeping, 0u);
		GhWriteOnce32(&ch->RxHdr->cons_sleeping, 0u);
		GhStreamSetGuestConnected(ch, 0u);
		GhMb();
		GhStreamRingDoorbell(ch, ch->Spec->TxDbQueue);
	}
	WdfSpinLockRelease(ch->IoLock);

	InterlockedExchange(&ch->Opened, 0);
}

static VOID NTAPI GhStreamEvtIoRead(
	_In_ WDFQUEUE Queue,
	_In_ WDFREQUEST Request,
	_In_ SIZE_T Length)
{
	WDFDEVICE device = WdfIoQueueGetDevice(Queue);
	PGH_STREAM_CHANNEL ch = GhStreamGetCtrlContext(device)->Channel;
	ULONG attempt;

	for (attempt = 0; attempt < 2u; attempt++) {
		if (GhStreamProcessReadRequest(ch, Request, Length, TRUE))
			return;
	}
	WdfRequestCompleteWithInformation(Request, STATUS_DEVICE_BUSY, 0);
}

static VOID NTAPI GhStreamEvtIoWrite(
	_In_ WDFQUEUE Queue,
	_In_ WDFREQUEST Request,
	_In_ SIZE_T Length)
{
	WDFDEVICE device = WdfIoQueueGetDevice(Queue);
	PGH_STREAM_CHANNEL ch = GhStreamGetCtrlContext(device)->Channel;
	ULONG attempt;

	for (attempt = 0; attempt < 2u; attempt++) {
		if (GhStreamProcessWriteRequest(ch, Request, Length, TRUE))
			return;
	}
	WdfRequestCompleteWithInformation(Request, STATUS_DEVICE_BUSY, 0);
}

static VOID NTAPI GhStreamEvtIoDeviceControl(
	_In_ WDFQUEUE Queue,
	_In_ WDFREQUEST Request,
	_In_ SIZE_T OutputBufferLength,
	_In_ SIZE_T InputBufferLength,
	_In_ ULONG IoControlCode)
{
	WDFDEVICE device = WdfIoQueueGetDevice(Queue);
	PGH_STREAM_CHANNEL ch = GhStreamGetCtrlContext(device)->Channel;
	PGH_STREAM_CHANNEL_INFO infoOut = NULL;
	SIZE_T outLen = 0;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(InputBufferLength);

	if (IoControlCode != IOCTL_GH_STREAM_GET_INFO) {
		WdfRequestComplete(Request, STATUS_INVALID_DEVICE_REQUEST);
		return;
	}
	if (OutputBufferLength < sizeof(GH_STREAM_CHANNEL_INFO)) {
		WdfRequestComplete(Request, STATUS_BUFFER_TOO_SMALL);
		return;
	}

	status = WdfRequestRetrieveOutputBuffer(Request,
						sizeof(GH_STREAM_CHANNEL_INFO),
						(PVOID *)&infoOut, &outLen);
	if (!NT_SUCCESS(status)) {
		WdfRequestComplete(Request, status);
		return;
	}

	WdfSpinLockAcquire(ch->IoLock);
	RtlZeroMemory(infoOut, sizeof(*infoOut));
	infoOut->ChannelId = ch->Spec->ChannelId;
	infoOut->TxRingSize = ch->TxSize;
	infoOut->RxRingSize = ch->RxSize;
	infoOut->Epoch = (uint32_t)InterlockedCompareExchange(&ch->Epoch, 0, 0);
	if (ch->TxHdr && ch->RxHdr) {
		infoOut->HostConnected = GhStreamHostConnected(ch) ? 1u : 0u;
		infoOut->DirectShm = GhReadOnce32(
			GhRingSvcStateU32(ch->RxHdr, GH_STREAM_STATE_DIRECT_SHM_OFF));
		infoOut->TxPendingBytes =
			GhReadOnce64(&ch->TxHdr->head) -
			GhLoadAcquire64(&ch->TxHdr->tail);
		infoOut->RxAvailableBytes =
			GhLoadAcquire64(&ch->RxHdr->head) -
			GhReadOnce64(&ch->RxHdr->tail);
	}
	WdfSpinLockRelease(ch->IoLock);

	WdfRequestCompleteWithInformation(Request, STATUS_SUCCESS,
					  sizeof(GH_STREAM_CHANNEL_INFO));
}
