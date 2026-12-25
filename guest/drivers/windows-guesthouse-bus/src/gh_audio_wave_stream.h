/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * WaveRT stream buffer/state management, MSI-X DPCs, and
 * IMiniportWaveRTStreamNotification for ghaudio.sys (included by gh_audio_wave.c).
 */

#pragma once

/* ------------------------------------------------------------------------
 * WaveRT Stream Allocation, Format Configuration, State & Position
 * ------------------------------------------------------------------------ */

NTSTATUS GhAudioAllocateWaveRtBuffer(
	_In_ PGH_AUDIO_STREAM Stream,
	_In_ ULONG RequestedBytes,
	_Out_ PMDL *OutMdl)
{
	PHYSICAL_ADDRESS highest;
	ULONG allocBytes;
	UCHAR *buf;
	PMDL mdl;

	if (!Stream || !OutMdl)
		return STATUS_INVALID_PARAMETER;

	allocBytes = (RequestedBytes >= PAGE_SIZE && RequestedBytes <= (128u * 1024u))
			     ? RequestedBytes : GH_AUDIO_WAVERT_BUF_BYTES;
	allocBytes = GhAlignUp32(allocBytes, PAGE_SIZE);

	highest.QuadPart = (LONGLONG)0xFFFFFFFFFFFFFFFFULL;
	buf = (UCHAR *)MmAllocateContiguousMemory(allocBytes, highest);
	if (!buf)
		return STATUS_INSUFFICIENT_RESOURCES;
	RtlZeroMemory(buf, allocBytes);

	mdl = IoAllocateMdl(buf, allocBytes, FALSE, FALSE, NULL);
	if (!mdl) {
		MmFreeContiguousMemory(buf);
		return STATUS_INSUFFICIENT_RESOURCES;
	}
	MmBuildMdlForNonPagedPool(mdl);

	Stream->CyclicBuf = buf;
	Stream->CyclicMdl = mdl;
	Stream->BufferBytes = allocBytes;
	Stream->PortAllocated = FALSE;
	*OutMdl = mdl;
	return STATUS_SUCCESS;
}

VOID GhAudioFreeWaveRtBuffer(_In_ PGH_AUDIO_STREAM Stream)
{
	if (!Stream || Stream->PortAllocated)
		return;
	if (Stream->CyclicMdl) {
		IoFreeMdl(Stream->CyclicMdl);
		Stream->CyclicMdl = NULL;
	}
	if (Stream->CyclicBuf) {
		MmFreeContiguousMemory(Stream->CyclicBuf);
		Stream->CyclicBuf = NULL;
	}
	Stream->BufferBytes = 0u;
}

static NTSTATUS GhAudioExtractWaveFormat(
	_In_ PKSDATAFORMAT DataFormat,
	_Out_ WAVEFORMATEX *OutFmt)
{
	const KSDATAFORMAT_WAVEFORMATEX *wf;

	if (!DataFormat || !OutFmt)
		return STATUS_INVALID_PARAMETER;
	if (DataFormat->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEX))
		return STATUS_INVALID_PARAMETER;

	wf = (const KSDATAFORMAT_WAVEFORMATEX *)DataFormat;
	*OutFmt = wf->WaveFormatEx;

	if (OutFmt->wFormatTag == WAVE_FORMAT_EXTENSIBLE) {
		const KSDATAFORMAT_WAVEFORMATEXTENSIBLE *wfe;

		if (DataFormat->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEXTENSIBLE))
			return STATUS_INVALID_PARAMETER;
		wfe = (const KSDATAFORMAT_WAVEFORMATEXTENSIBLE *)DataFormat;
		if (IsEqualGUID(&wfe->WaveFormatExt.SubFormat, &GhGuidSubFormatPcm))
			OutFmt->wFormatTag = WAVE_FORMAT_PCM;
		else if (IsEqualGUID(&wfe->WaveFormatExt.SubFormat, &GhGuidSubFormatFloat))
			OutFmt->wFormatTag = WAVE_FORMAT_IEEE_FLOAT;
		else
			return STATUS_NOT_SUPPORTED;
	}

	return STATUS_SUCCESS;
}

NTSTATUS GhAudioConfigureFormat(
	_In_ PGH_AUDIO_ADAPTER Adapter,
	_In_ PGH_AUDIO_STREAM Stream,
	_In_ const WAVEFORMATEX *Fmt)
{
	uint16_t wireFmt;
	ULONG frameBytes;
	KIRQL irql;

	if (!Adapter || !Stream || !Fmt)
		return STATUS_INVALID_PARAMETER;

	if (Fmt->nSamplesPerSec != GH_AUDIO_DEFAULT_RATE ||
	    Fmt->nChannels != GH_AUDIO_DEFAULT_CHANNELS) {
		return STATUS_NOT_SUPPORTED;
	}

	if (Fmt->wFormatTag == WAVE_FORMAT_PCM && Fmt->wBitsPerSample == 16u) {
		wireFmt = GH_AUDIO_FMT_S16_LE;
		frameBytes = 4u;
	} else if (Fmt->wFormatTag == WAVE_FORMAT_IEEE_FLOAT &&
		   Fmt->wBitsPerSample == 32u &&
		   (Adapter->Capabilities & GH_AUDIO_CAP_FMT_F32_LE) != 0u) {
		wireFmt = GH_AUDIO_FMT_F32_LE;
		frameBytes = 8u;
	} else {
		return STATUS_NOT_SUPPORTED;
	}

	KeAcquireSpinLock(&Stream->Lock, &irql);
	Stream->SampleRate = Fmt->nSamplesPerSec;
	Stream->Channels = Fmt->nChannels;
	Stream->WireFormat = wireFmt;
	Stream->FrameBytes = frameBytes;
	Stream->PeriodFrames = GH_AUDIO_DEFAULT_PERIOD_FRAMES;

	if (!Stream->IsCapture) {
		GhWriteOnce32(&Adapter->Hdr->playback_rate, Stream->SampleRate);
		Adapter->Hdr->playback_channels = Stream->Channels;
		Adapter->Hdr->playback_format = wireFmt;
		GhWriteOnce32(&Adapter->Hdr->playback_period_frames, Stream->PeriodFrames);
	} else {
		GhWriteOnce32(&Adapter->Hdr->capture_rate, Stream->SampleRate);
		Adapter->Hdr->capture_channels = Stream->Channels;
		Adapter->Hdr->capture_format = wireFmt;
		GhWriteOnce32(&Adapter->Hdr->capture_period_frames, Stream->PeriodFrames);
	}
	GhMb();
	KeReleaseSpinLock(&Stream->Lock, irql);

	return STATUS_SUCCESS;
}

/*
 * A stream begins at the start of its buffer. Windows goes STOP, ACQUIRE, PAUSE,
 * RUN, so this is done on the way to STOP and with every new buffer, not at RUN,
 * which may also be the end of a pause.
 */
static VOID GhAudioRewindLocked(PGH_AUDIO_STREAM Stream)
{
	Stream->PushedTotalFrames = 0ULL;
	Stream->CyclicCursorBytes = 0u;
	Stream->LastNotifiedSlot = 0ULL;
}

NTSTATUS GhAudioSetStreamState(
	_In_ PGH_AUDIO_ADAPTER Adapter,
	_In_ PGH_AUDIO_STREAM Stream,
	_In_ KSSTATE NewState)
{
	KIRQL irql;

	if (!Adapter || !Stream || !Adapter->Hdr)
		return STATUS_INVALID_PARAMETER;
	if (InterlockedCompareExchange(&Adapter->Removing, 0, 0) != 0)
		return STATUS_DEVICE_REMOVED;

	KeAcquireSpinLock(&Stream->Lock, &irql);

	if (NewState == KSSTATE_RUN) {
		if (!Stream->IsCapture) {
			Stream->State = KSSTATE_RUN;
			GhAudioPbStartHostLocked(Adapter);
			GhAudioArmIdleTimerLocked(Adapter, GH_AUDIO_IDLE_POLL_MS);
		} else if (Adapter->HasCapture && Adapter->CapRing) {
			if (Stream->PushedTotalFrames == 0ULL) {
				uint64_t head = GhLoadAcquire64(&Adapter->CapRing->head);
				GhStoreRelease64(&Adapter->CapRing->tail, head);
			}
			Stream->State = KSSTATE_RUN;
			Stream->HostActive = TRUE;
			GhStoreRelease32(&Adapter->CapRing->irq_state, GH_IRQ_ARMED);
			GhStoreRelease32(&Adapter->Hdr->capture_active, 1u);
			GhAudioRingDoorbell(Adapter, GH_AUDIO_QUEUE_CAPTURE, 1u);
		}
	} else {
		Stream->State = NewState;
		Stream->HostActive = FALSE;
		if (NewState == KSSTATE_STOP)
			GhAudioRewindLocked(Stream);
		if (!Stream->IsCapture) {
			GhStoreRelease32(&Adapter->Hdr->playback_active, 0u);
			GhAudioRingDoorbell(Adapter, GH_AUDIO_QUEUE_PLAYBACK, 0u);
			if (Adapter->IdleTimerArmed) {
				KeCancelTimer(&Adapter->IdleTimer);
				Adapter->IdleTimerArmed = FALSE;
			}
		} else if (Adapter->HasCapture) {
			GhStoreRelease32(&Adapter->Hdr->capture_active, 0u);
			GhAudioRingDoorbell(Adapter, GH_AUDIO_QUEUE_CAPTURE, 0u);
		}
	}

	KeReleaseSpinLock(&Stream->Lock, irql);
	return STATUS_SUCCESS;
}

NTSTATUS GhAudioGetStreamPosition(
	_In_ PGH_AUDIO_ADAPTER Adapter,
	_In_ PGH_AUDIO_STREAM Stream,
	_Out_ PKSAUDIO_POSITION Position)
{
	KIRQL irql;

	if (!Adapter || !Stream || !Position || Stream->BufferBytes == 0u)
		return STATUS_INVALID_PARAMETER;

	KeAcquireSpinLock(&Stream->Lock, &irql);
	if (!Stream->IsCapture) {
		if (Stream->State == KSSTATE_RUN)
			GhAudioPbFeedLocked(Adapter);
		Position->PlayOffset = (ULONGLONG)Stream->CyclicCursorBytes;
		Position->WriteOffset = (ULONGLONG)Stream->CyclicCursorBytes;
	} else {
		if (Stream->State == KSSTATE_RUN)
			GhAudioCapDrainLocked(Adapter);
		Position->PlayOffset = (ULONGLONG)Stream->CyclicCursorBytes;
		Position->WriteOffset = (ULONGLONG)Stream->CyclicCursorBytes;
	}
	KeReleaseSpinLock(&Stream->Lock, irql);

	return STATUS_SUCCESS;
}

/* ------------------------------------------------------------------------
 * MSI-X 24/25 DPCs & Host Epoch Reset Handler
 * ------------------------------------------------------------------------ */

static VOID NTAPI GhAudioPbMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PGH_AUDIO_ADAPTER adapter = (PGH_AUDIO_ADAPTER)Context;
	PKEVENT notifyEv = NULL;
	KIRQL irql;

	UNREFERENCED_PARAMETER(Vector);

	KeAcquireSpinLock(&adapter->Playback.Lock, &irql);
	if (adapter->Playback.State == KSSTATE_RUN) {
		GhAudioPbFeedLocked(adapter);
		GhStoreRelease32(&adapter->PbRing->irq_state, GH_IRQ_ARMED);
		GhMb();
		/* Dekker re-check: catch frames CoreAudio drained before irq_state was re-armed. */
		GhAudioPbFeedLocked(adapter);

		notifyEv = GhAudioPbNotifyLocked(&adapter->Playback);
		GhAudioPbPaceTimerLocked(adapter);
	}
	KeReleaseSpinLock(&adapter->Playback.Lock, irql);

	if (notifyEv)
		KeSetEvent(notifyEv, IO_NO_INCREMENT, FALSE);
}

static VOID NTAPI GhAudioCapMsixDpc(_In_ PVOID Context, _In_ ULONG Vector)
{
	PGH_AUDIO_ADAPTER adapter = (PGH_AUDIO_ADAPTER)Context;
	PKEVENT notifyEv = NULL;
	KIRQL irql;

	UNREFERENCED_PARAMETER(Vector);

	KeAcquireSpinLock(&adapter->Capture.Lock, &irql);
	if (adapter->Capture.State == KSSTATE_RUN) {
		GhAudioCapDrainLocked(adapter);
		GhStoreRelease32(&adapter->CapRing->irq_state, GH_IRQ_ARMED);
		GhMb();
		/* Dekker re-check: catch frames produced before irq_state was re-armed. */
		GhAudioCapDrainLocked(adapter);

		if (GhAudioShouldNotifyLocked(&adapter->Capture,
						adapter->Capture.PushedTotalFrames)) {
			notifyEv = adapter->Capture.NotifyEvent;
		}
	}
	KeReleaseSpinLock(&adapter->Capture.Lock, irql);

	if (notifyEv)
		KeSetEvent(notifyEv, IO_NO_INCREMENT, FALSE);
}

static VOID NTAPI GhAudioOnEpoch(_In_ PVOID Context, _In_ ULONG NewEpoch)
{
	PGH_AUDIO_ADAPTER adapter = (PGH_AUDIO_ADAPTER)Context;

	InterlockedExchange(&adapter->Epoch, (LONG)NewEpoch);
	if (InterlockedCompareExchange(&adapter->Removing, 0, 0) != 0)
		return;

	(void)GhAudioSetStreamState(adapter, &adapter->Playback, KSSTATE_STOP);
	if (adapter->HasCapture)
		(void)GhAudioSetStreamState(adapter, &adapter->Capture, KSSTATE_STOP);
}

VOID GhAudioCleanupAdapter(_In_ PGH_AUDIO_ADAPTER Adapter)
{
	if (!Adapter)
		return;

	InterlockedExchange(&Adapter->Removing, 1);

	if (Adapter->IdleTimerArmed) {
		KeCancelTimer(&Adapter->IdleTimer);
		Adapter->IdleTimerArmed = FALSE;
	}

	if (Adapter->Hdr) {
		GhStoreRelease32(&Adapter->Hdr->playback_active, 0u);
		GhStoreRelease32(&Adapter->Hdr->capture_active, 0u);
	}
	if (Adapter->PbRing)
		GhWriteOnce32(&Adapter->PbRing->irq_state, GH_IRQ_FIRED);
	if (Adapter->CapRing)
		GhWriteOnce32(&Adapter->CapRing->irq_state, GH_IRQ_FIRED);
	GhMb();

	GhAudioRingDoorbell(Adapter, GH_AUDIO_QUEUE_PLAYBACK, 0u);
	if (Adapter->HasCapture)
		GhAudioRingDoorbell(Adapter, GH_AUDIO_QUEUE_CAPTURE, 0u);

	if (Adapter->BusIfAcquired) {
		if (Adapter->EpochRegistered) {
			Adapter->BusIf.UnregisterEpochCallback(
				Adapter->BusIf.InterfaceHeader.Context,
				GH_BUS_SVC_AUDIO);
			Adapter->EpochRegistered = FALSE;
		}
		if (Adapter->CapMsixRegistered) {
			Adapter->BusIf.UnregisterMsixHandler(
				Adapter->BusIf.InterfaceHeader.Context,
				Adapter->CapMsix);
			Adapter->CapMsixRegistered = FALSE;
		}
		if (Adapter->PbMsixRegistered) {
			Adapter->BusIf.UnregisterMsixHandler(
				Adapter->BusIf.InterfaceHeader.Context,
				Adapter->PbMsix);
			Adapter->PbMsixRegistered = FALSE;
		}
		KeFlushQueuedDpcs();

		Adapter->BusIf.InterfaceHeader.InterfaceDereference(
			Adapter->BusIf.InterfaceHeader.Context);
		Adapter->BusIfAcquired = FALSE;
	}

	GhAudioFreeWaveRtBuffer(&Adapter->Playback);
	GhAudioFreeWaveRtBuffer(&Adapter->Capture);
	ExFreePoolWithTag(Adapter, GHBUS_POOL_TAG_AUDIO);
}

/* ------------------------------------------------------------------------
 * COM IMiniportWaveRTStreamNotification Implementation
 * ------------------------------------------------------------------------ */

static VOID GhWaveStreamReleaseBuffer(PGH_WAVERT_STREAM Ws,
					PMDL AudioBufferMdl)
{
	PGH_AUDIO_STREAM stream = Ws->Stream;
	UCHAR *buf = NULL;
	PMDL mdl = NULL;
	BOOLEAN portAlloc = FALSE;
	KIRQL irql;

	KeAcquireSpinLock(&stream->Lock, &irql);
	buf = stream->CyclicBuf;
	mdl = stream->CyclicMdl;
	portAlloc = stream->PortAllocated;
	stream->CyclicBuf = NULL;
	stream->CyclicMdl = NULL;
	stream->BufferBytes = 0u;
	stream->PortAllocated = FALSE;
	KeReleaseSpinLock(&stream->Lock, irql);

	if (!mdl)
		mdl = AudioBufferMdl;

	if (portAlloc && Ws->PortStream) {
		if (buf && mdl) {
			Ws->PortStream->lpVtbl->UnmapAllocatedPages(
				(GH_COM_THIS)Ws->PortStream, buf, mdl);
		}
		if (mdl) {
			Ws->PortStream->lpVtbl->FreePagesFromMdl(
				(GH_COM_THIS)Ws->PortStream, mdl);
		}
	} else {
		if (mdl)
			IoFreeMdl(mdl);
		if (buf)
			MmFreeContiguousMemory(buf);
	}
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_QueryInterface(
	_In_ GH_COM_THIS This,
	_In_ REFIID InterfaceId,
	_COM_Outptr_ PVOID *Object)
{
	IMiniportWaveRTStreamNotification *iface =
		(IMiniportWaveRTStreamNotification *)This;

	if (!Object)
		return STATUS_INVALID_PARAMETER;

	if (IsEqualGUID(InterfaceId, &IID_IUnknown) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniportWaveRTStream) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniportWaveRTStreamNotification)) {
		iface->lpVtbl->AddRef(This);
		*Object = iface;
		return STATUS_SUCCESS;
	}

	*Object = NULL;
	return STATUS_INVALID_PARAMETER;
}

static ULONG STDMETHODCALLTYPE GhWaveStream_AddRef(_In_ GH_COM_THIS This)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);

	return (ULONG)InterlockedIncrement(&ws->RefCount);
}

static ULONG STDMETHODCALLTYPE GhWaveStream_Release(_In_ GH_COM_THIS This)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);
	LONG count = InterlockedDecrement(&ws->RefCount);

	if (count == 0) {
		KIRQL irql;

		if (ws->Adapter && ws->Stream) {
			(void)GhAudioSetStreamState(ws->Adapter, ws->Stream, KSSTATE_STOP);
			KeAcquireSpinLock(&ws->Stream->Lock, &irql);
			ws->Stream->NotifyEvent = NULL;
			KeReleaseSpinLock(&ws->Stream->Lock, irql);
			GhWaveStreamReleaseBuffer(ws, NULL);
		}
		if (ws->PortStream) {
			ws->PortStream->lpVtbl->Release((GH_COM_THIS)ws->PortStream);
			ws->PortStream = NULL;
		}
		if (ws->Adapter) {
			GhAudioAdapterRelease(ws->Adapter);
			ws->Adapter = NULL;
		}
		ExFreePoolWithTag(ws, GHBUS_POOL_TAG_AUDIO);
	}
	return (ULONG)count;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_SetFormat(
	_In_ GH_COM_THIS This,
	_In_ PKSDATAFORMAT DataFormat)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);
	WAVEFORMATEX fmt;
	NTSTATUS status;

	status = GhAudioExtractWaveFormat(DataFormat, &fmt);
	if (!NT_SUCCESS(status))
		return status;
	return GhAudioConfigureFormat(ws->Adapter, ws->Stream, &fmt);
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_SetState(
	_In_ GH_COM_THIS This,
	_In_ KSSTATE State)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);

	return GhAudioSetStreamState(ws->Adapter, ws->Stream, State);
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_GetPosition(
	_In_ GH_COM_THIS This,
	_Out_ PKSAUDIO_POSITION Position)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);

	return GhAudioGetStreamPosition(ws->Adapter, ws->Stream, Position);
}

static NTSTATUS GhWaveStreamAllocateBufferImpl(
	_In_ GH_COM_THIS This,
	_In_ ULONG NotificationCount,
	_In_ ULONG RequestedSize,
	_Out_ PMDL *AudioBufferMdl,
	_Out_ ULONG *ActualSize,
	_Out_ ULONG *OffsetFromFirstPage,
	_Out_ MEMORY_CACHING_TYPE *CacheType)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);
	PGH_AUDIO_STREAM stream = ws->Stream;
	PHYSICAL_ADDRESS highest;
	ULONG frameBytes;
	ULONG minBytes;
	ULONG alignUnit;
	ULONG allocBytes;
	PMDL mdl = NULL;
	UCHAR *buf = NULL;
	KIRQL irql;

	if (!AudioBufferMdl || !ActualSize || !OffsetFromFirstPage || !CacheType)
		return STATUS_INVALID_PARAMETER;

	GhWaveStreamReleaseBuffer(ws, NULL);

	frameBytes = (stream->FrameBytes > 0u) ? stream->FrameBytes : 4u;
	minBytes = GH_AUDIO_TARGET_INFLIGHT_FRAMES * 2u * frameBytes;
	allocBytes = (RequestedSize >= PAGE_SIZE && RequestedSize <= (128u * 1024u))
			     ? RequestedSize : GH_AUDIO_WAVERT_BUF_BYTES;
	if (allocBytes < minBytes)
		allocBytes = minBytes;
	alignUnit = (NotificationCount == 3u) ? (3u * PAGE_SIZE) : PAGE_SIZE;
	allocBytes = GhAlignUp32(allocBytes, alignUnit);

	if (ws->PortStream) {
		highest.QuadPart = (LONGLONG)0xFFFFFFFFFFFFFFFFULL;
		mdl = ws->PortStream->lpVtbl->AllocatePagesForMdl(
			(GH_COM_THIS)ws->PortStream, highest, allocBytes);
		if (!mdl)
			return STATUS_INSUFFICIENT_RESOURCES;

		buf = (UCHAR *)ws->PortStream->lpVtbl->MapAllocatedPages(
			(GH_COM_THIS)ws->PortStream, mdl, MmCached);
		if (!buf) {
			ws->PortStream->lpVtbl->FreePagesFromMdl(
				(GH_COM_THIS)ws->PortStream, mdl);
			return STATUS_INSUFFICIENT_RESOURCES;
		}
		RtlZeroMemory(buf, allocBytes);

		KeAcquireSpinLock(&stream->Lock, &irql);
		stream->CyclicBuf = buf;
		stream->CyclicMdl = mdl;
		stream->BufferBytes = allocBytes;
		stream->NotificationCount = NotificationCount;
		GhAudioRewindLocked(stream);
		stream->PortAllocated = TRUE;
		KeReleaseSpinLock(&stream->Lock, irql);
	} else {
		NTSTATUS status = GhAudioAllocateWaveRtBuffer(stream, allocBytes, &mdl);

		if (!NT_SUCCESS(status))
			return status;
		KeAcquireSpinLock(&stream->Lock, &irql);
		stream->NotificationCount = NotificationCount;
		GhAudioRewindLocked(stream);
		KeReleaseSpinLock(&stream->Lock, irql);
	}

	*AudioBufferMdl = mdl;
	*ActualSize = allocBytes;
	*OffsetFromFirstPage = 0u;
	*CacheType = MmCached;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_AllocateAudioBuffer(
	_In_ GH_COM_THIS This,
	_In_ ULONG RequestedSize,
	_Out_ PMDL *AudioBufferMdl,
	_Out_ ULONG *ActualSize,
	_Out_ ULONG *OffsetFromFirstPage,
	_Out_ MEMORY_CACHING_TYPE *CacheType)
{
	return GhWaveStreamAllocateBufferImpl(
		This, 0u, RequestedSize, AudioBufferMdl, ActualSize,
		OffsetFromFirstPage, CacheType);
}

static VOID STDMETHODCALLTYPE GhWaveStream_FreeAudioBuffer(
	_In_ GH_COM_THIS This,
	_In_opt_ PMDL AudioBufferMdl,
	_In_ ULONG BufferSize)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);

	UNREFERENCED_PARAMETER(BufferSize);
	GhWaveStreamReleaseBuffer(ws, AudioBufferMdl);
}

static VOID STDMETHODCALLTYPE GhWaveStream_GetHWLatency(
	_In_ GH_COM_THIS This,
	_Out_ KSRTAUDIO_HWLATENCY *HwLatency)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);

	if (HwLatency) {
		/* No frame from the position on is read; the ring holds the delay (100 ns). */
		HwLatency->FifoSize = 0u;
		HwLatency->ChipsetDelay = 0u;
		HwLatency->CodecDelay = (ws->Stream && !ws->Stream->IsCapture)
						? (GH_AUDIO_TARGET_INFLIGHT_FRAMES * 10000u /
						   (GH_AUDIO_DEFAULT_RATE / 1000u))
						: 0u;
	}
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_GetPositionRegister(
	_In_ GH_COM_THIS This,
	_Out_ KSRTAUDIO_HWREGISTER *Register)
{
	UNREFERENCED_PARAMETER(This);
	UNREFERENCED_PARAMETER(Register);

	return STATUS_NOT_SUPPORTED;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_GetClockRegister(
	_In_ GH_COM_THIS This,
	_Out_ KSRTAUDIO_HWREGISTER *Register)
{
	UNREFERENCED_PARAMETER(This);
	UNREFERENCED_PARAMETER(Register);

	return STATUS_NOT_SUPPORTED;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_AllocateBufferWithNotification(
	_In_ GH_COM_THIS This,
	_In_ ULONG NotificationCount,
	_In_ ULONG RequestedSize,
	_Out_ PMDL *AudioBufferMdl,
	_Out_ ULONG *ActualSize,
	_Out_ ULONG *OffsetFromFirstPage,
	_Out_ MEMORY_CACHING_TYPE *CacheType)
{
	if (NotificationCount == 0u || NotificationCount > 4u)
		return STATUS_INVALID_PARAMETER;

	return GhWaveStreamAllocateBufferImpl(
		This, NotificationCount, RequestedSize, AudioBufferMdl, ActualSize,
		OffsetFromFirstPage, CacheType);
}

static VOID STDMETHODCALLTYPE GhWaveStream_FreeBufferWithNotification(
	_In_ GH_COM_THIS This,
	_In_ PMDL AudioBufferMdl,
	_In_ ULONG BufferSize)
{
	GhWaveStream_FreeAudioBuffer(This, AudioBufferMdl, BufferSize);
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_RegisterNotificationEvent(
	_In_ GH_COM_THIS This,
	_In_ PKEVENT NotificationEvent)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);
	KIRQL irql;

	if (!NotificationEvent)
		return STATUS_INVALID_PARAMETER;

	KeAcquireSpinLock(&ws->Stream->Lock, &irql);
	ws->Stream->NotifyEvent = NotificationEvent;
	KeReleaseSpinLock(&ws->Stream->Lock, irql);
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveStream_UnregisterNotificationEvent(
	_In_ GH_COM_THIS This,
	_In_ PKEVENT NotificationEvent)
{
	PGH_WAVERT_STREAM ws = CONTAINING_RECORD(This, GH_WAVERT_STREAM, Iface);
	KIRQL irql;

	KeAcquireSpinLock(&ws->Stream->Lock, &irql);
	if (ws->Stream->NotifyEvent == NotificationEvent)
		ws->Stream->NotifyEvent = NULL;
	KeReleaseSpinLock(&ws->Stream->Lock, irql);
	return STATUS_SUCCESS;
}

static IMiniportWaveRTStreamNotificationVtbl GhWaveStreamVtbl = {
	GhWaveStream_QueryInterface,
	GhWaveStream_AddRef,
	GhWaveStream_Release,
	GhWaveStream_SetFormat,
	GhWaveStream_SetState,
	GhWaveStream_GetPosition,
	GhWaveStream_AllocateAudioBuffer,
	GhWaveStream_FreeAudioBuffer,
	GhWaveStream_GetHWLatency,
	GhWaveStream_GetPositionRegister,
	GhWaveStream_GetClockRegister,
	GhWaveStream_AllocateBufferWithNotification,
	GhWaveStream_FreeBufferWithNotification,
	GhWaveStream_RegisterNotificationEvent,
	GhWaveStream_UnregisterNotificationEvent,
};
