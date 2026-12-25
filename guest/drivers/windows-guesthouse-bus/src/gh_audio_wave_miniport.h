/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * WaveRT and Topology KS filter descriptors and COM miniports
 * for ghaudio.sys (included by gh_audio_wave.c).
 */

#pragma once

/* ------------------------------------------------------------------------
 * WaveRT Filter Descriptor Tables & COM IMiniportWaveRT Implementation
 * ------------------------------------------------------------------------ */

static KSDATARANGE_AUDIO GhWavePcmDataRange = {
	{
		{
			sizeof(KSDATARANGE_AUDIO),
			0u,
			0u,
			0u,
			GH_GUID_INIT(STATIC_KSDATAFORMAT_TYPE_AUDIO),
			GH_GUID_INIT(STATIC_KSDATAFORMAT_SUBTYPE_PCM),
			GH_GUID_INIT(STATIC_KSDATAFORMAT_SPECIFIER_WAVEFORMATEX)
		}
	},
	GH_AUDIO_DEFAULT_CHANNELS,
	16u,
	16u,
	GH_AUDIO_DEFAULT_RATE,
	GH_AUDIO_DEFAULT_RATE
};

static KSDATARANGE_AUDIO GhWaveFloatDataRange = {
	{
		{
			sizeof(KSDATARANGE_AUDIO),
			0u,
			0u,
			0u,
			GH_GUID_INIT(STATIC_KSDATAFORMAT_TYPE_AUDIO),
			GH_GUID_INIT(STATIC_KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
			GH_GUID_INIT(STATIC_KSDATAFORMAT_SPECIFIER_WAVEFORMATEX)
		}
	},
	GH_AUDIO_DEFAULT_CHANNELS,
	32u,
	32u,
	GH_AUDIO_DEFAULT_RATE,
	GH_AUDIO_DEFAULT_RATE
};

static KSDATARANGE GhWaveBridgeDataRange = {
	{
		sizeof(KSDATARANGE),
		0u,
		0u,
		0u,
		GH_GUID_INIT(STATIC_KSDATAFORMAT_TYPE_AUDIO),
		GH_GUID_INIT(STATIC_KSDATAFORMAT_SUBTYPE_ANALOG),
		GH_GUID_INIT(STATIC_KSDATAFORMAT_SPECIFIER_NONE)
	}
};

static PKSDATARANGE GhWaveHostRanges[] = {
	(PKSDATARANGE)&GhWavePcmDataRange,
	(PKSDATARANGE)&GhWaveFloatDataRange,
};

static PKSDATARANGE GhWavePcmOnlyRanges[] = {
	(PKSDATARANGE)&GhWavePcmDataRange,
};

static PKSDATARANGE GhWaveBridgeRanges[] = {
	&GhWaveBridgeDataRange,
};

static const PCPIN_DESCRIPTOR GhWavePinsFull[] = {
	/* Pin 0: Render host sink */
	{
		1u, 1u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveHostRanges), GhWaveHostRanges,
			KSPIN_DATAFLOW_IN,
			KSPIN_COMMUNICATION_SINK,
			&GhGuidCategoryAudio,
			NULL,
			{ 0 }
		}
	},
	/* Pin 1: Render bridge output -> Topology */
	{
		0u, 0u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveBridgeRanges), GhWaveBridgeRanges,
			KSPIN_DATAFLOW_OUT,
			KSPIN_COMMUNICATION_NONE,
			&GhGuidCategoryAudio,
			NULL,
			{ 0 }
		}
	},
	/* Pin 2: Capture bridge input <- Topology */
	{
		0u, 0u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveBridgeRanges), GhWaveBridgeRanges,
			KSPIN_DATAFLOW_IN,
			KSPIN_COMMUNICATION_NONE,
			&GhGuidCategoryAudio,
			NULL,
			{ 0 }
		}
	},
	/* Pin 3: Capture host source */
	{
		1u, 1u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWavePcmOnlyRanges), GhWavePcmOnlyRanges,
			KSPIN_DATAFLOW_OUT,
			KSPIN_COMMUNICATION_SINK,
			&GhGuidCategoryAudio,
			NULL,
			{ 0 }
		}
	},
};

static const PCNODE_DESCRIPTOR GhWaveNodesFull[] = {
	{ 0u, NULL, &GhGuidNodeDac, NULL },
	{ 0u, NULL, &GhGuidNodeAdc, NULL },
};

static const PCCONNECTION_DESCRIPTOR GhWaveConnsFull[] = {
	{ PCFILTER_NODE, GH_WAVE_PIN_RENDER_HOST,   0u, 1u },
	{ 0u,            0u,                          PCFILTER_NODE, GH_WAVE_PIN_RENDER_BRIDGE },
	{ PCFILTER_NODE, GH_WAVE_PIN_CAPTURE_BRIDGE, 1u, 1u },
	{ 1u,            0u,                          PCFILTER_NODE, GH_WAVE_PIN_CAPTURE_HOST },
};

static const GUID GhWaveCategoriesRenderOnly[] = {
	GH_GUID_INIT(STATIC_KSCATEGORY_AUDIO),
	GH_GUID_INIT(STATIC_KSCATEGORY_RENDER),
	GH_GUID_INIT(STATIC_KSCATEGORY_REALTIME),
};

static const GUID GhWaveCategoriesFull[] = {
	GH_GUID_INIT(STATIC_KSCATEGORY_AUDIO),
	GH_GUID_INIT(STATIC_KSCATEGORY_RENDER),
	GH_GUID_INIT(STATIC_KSCATEGORY_CAPTURE),
	GH_GUID_INIT(STATIC_KSCATEGORY_REALTIME),
};

static PCFILTER_DESCRIPTOR GhWaveFilterDescRenderOnly = {
	0u,
	NULL,
	sizeof(PCPIN_DESCRIPTOR),
	2u,
	GhWavePinsFull,
	sizeof(PCNODE_DESCRIPTOR),
	1u,
	GhWaveNodesFull,
	2u,
	GhWaveConnsFull,
	ARRAYSIZE(GhWaveCategoriesRenderOnly),
	GhWaveCategoriesRenderOnly
};

static PCFILTER_DESCRIPTOR GhWaveFilterDescFull = {
	0u,
	NULL,
	sizeof(PCPIN_DESCRIPTOR),
	ARRAYSIZE(GhWavePinsFull),
	GhWavePinsFull,
	sizeof(PCNODE_DESCRIPTOR),
	ARRAYSIZE(GhWaveNodesFull),
	GhWaveNodesFull,
	ARRAYSIZE(GhWaveConnsFull),
	GhWaveConnsFull,
	ARRAYSIZE(GhWaveCategoriesFull),
	GhWaveCategoriesFull
};

static NTSTATUS STDMETHODCALLTYPE GhWaveMiniport_QueryInterface(
	_In_ GH_COM_THIS This,
	_In_ REFIID InterfaceId,
	_COM_Outptr_ PVOID *Object)
{
	IMiniportWaveRT *iface = (IMiniportWaveRT *)This;

	if (!Object)
		return STATUS_INVALID_PARAMETER;

	if (IsEqualGUID(InterfaceId, &IID_IUnknown) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniport) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniportWaveRT)) {
		iface->lpVtbl->AddRef(This);
		*Object = iface;
		return STATUS_SUCCESS;
	}

	*Object = NULL;
	return STATUS_INVALID_PARAMETER;
}

static ULONG STDMETHODCALLTYPE GhWaveMiniport_AddRef(_In_ GH_COM_THIS This)
{
	PGH_WAVERT_MINIPORT mp = CONTAINING_RECORD(This, GH_WAVERT_MINIPORT, Iface);

	return (ULONG)InterlockedIncrement(&mp->RefCount);
}

static ULONG STDMETHODCALLTYPE GhWaveMiniport_Release(_In_ GH_COM_THIS This)
{
	PGH_WAVERT_MINIPORT mp = CONTAINING_RECORD(This, GH_WAVERT_MINIPORT, Iface);
	LONG count = InterlockedDecrement(&mp->RefCount);

	if (count == 0) {
		if (mp->Port) {
			mp->Port->lpVtbl->Release((GH_COM_THIS)mp->Port);
			mp->Port = NULL;
		}
		if (mp->Adapter) {
			GhAudioAdapterRelease(mp->Adapter);
			mp->Adapter = NULL;
		}
		ExFreePoolWithTag(mp, GHBUS_POOL_TAG_AUDIO);
	}
	return (ULONG)count;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveMiniport_GetDescription(
	_In_ GH_COM_THIS This,
	_Out_ PPCFILTER_DESCRIPTOR *Description)
{
	PGH_WAVERT_MINIPORT mp = CONTAINING_RECORD(This, GH_WAVERT_MINIPORT, Iface);

	if (!Description)
		return STATUS_INVALID_PARAMETER;

	*Description = mp->Adapter->HasCapture
			       ? &GhWaveFilterDescFull
			       : &GhWaveFilterDescRenderOnly;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveMiniport_DataRangeIntersection(
	_In_ GH_COM_THIS This,
	_In_ ULONG PinId,
	_In_ PKSDATARANGE DataRange,
	_In_ PKSDATARANGE MatchingDataRange,
	_In_ ULONG OutputBufferLength,
	_Out_writes_bytes_to_opt_(OutputBufferLength, *ResultantFormatLength) PVOID ResultantFormat,
	_Out_ PULONG ResultantFormatLength)
{
	PGH_WAVERT_MINIPORT mp = CONTAINING_RECORD(This, GH_WAVERT_MINIPORT, Iface);
	const KSDATARANGE_AUDIO *req;
	PKSDATAFORMAT_WAVEFORMATEX outFmt;
	BOOLEAN wantFloat = FALSE;
	USHORT bits;

	UNREFERENCED_PARAMETER(MatchingDataRange);

	if (!DataRange || !ResultantFormatLength)
		return STATUS_INVALID_PARAMETER;
	if (PinId != GH_WAVE_PIN_RENDER_HOST && PinId != GH_WAVE_PIN_CAPTURE_HOST)
		return STATUS_NO_MATCH;
	if (DataRange->FormatSize < sizeof(KSDATARANGE_AUDIO))
		return STATUS_NO_MATCH;

	req = (const KSDATARANGE_AUDIO *)DataRange;
	if (!IsEqualGUID(&req->DataRange.MajorFormat, &GhGuidDataFormatAudio))
		return STATUS_NO_MATCH;
	if (req->MaximumChannels < GH_AUDIO_DEFAULT_CHANNELS ||
	    req->MinimumSampleFrequency > GH_AUDIO_DEFAULT_RATE ||
	    req->MaximumSampleFrequency < GH_AUDIO_DEFAULT_RATE) {
		return STATUS_NO_MATCH;
	}

	if (IsEqualGUID(&req->DataRange.SubFormat, &GhGuidSubFormatFloat)) {
		if (PinId != GH_WAVE_PIN_RENDER_HOST ||
		    (mp->Adapter->Capabilities & GH_AUDIO_CAP_FMT_F32_LE) == 0u ||
		    req->MinimumBitsPerSample > 32u || req->MaximumBitsPerSample < 32u) {
			return STATUS_NO_MATCH;
		}
		wantFloat = TRUE;
	} else if (IsEqualGUID(&req->DataRange.SubFormat, &GhGuidSubFormatPcm)) {
		if (req->MinimumBitsPerSample > 16u || req->MaximumBitsPerSample < 16u)
			return STATUS_NO_MATCH;
	} else {
		return STATUS_NO_MATCH;
	}

	*ResultantFormatLength = sizeof(KSDATAFORMAT_WAVEFORMATEX);
	if (OutputBufferLength == 0u)
		return STATUS_BUFFER_OVERFLOW;
	if (OutputBufferLength < sizeof(KSDATAFORMAT_WAVEFORMATEX) || !ResultantFormat)
		return STATUS_BUFFER_TOO_SMALL;

	bits = wantFloat ? 32u : 16u;
	outFmt = (PKSDATAFORMAT_WAVEFORMATEX)ResultantFormat;
	RtlZeroMemory(outFmt, sizeof(*outFmt));
	outFmt->DataFormat.FormatSize = sizeof(KSDATAFORMAT_WAVEFORMATEX);
	outFmt->DataFormat.SampleSize = (ULONG)(GH_AUDIO_DEFAULT_CHANNELS * (bits / 8u));
	outFmt->DataFormat.MajorFormat = GhGuidDataFormatAudio;
	outFmt->DataFormat.SubFormat = wantFloat ? GhGuidSubFormatFloat : GhGuidSubFormatPcm;
	outFmt->DataFormat.Specifier = GhGuidSpecifierWaveFormatEx;

	outFmt->WaveFormatEx.wFormatTag = wantFloat ? WAVE_FORMAT_IEEE_FLOAT : WAVE_FORMAT_PCM;
	outFmt->WaveFormatEx.nChannels = GH_AUDIO_DEFAULT_CHANNELS;
	outFmt->WaveFormatEx.nSamplesPerSec = GH_AUDIO_DEFAULT_RATE;
	outFmt->WaveFormatEx.wBitsPerSample = bits;
	outFmt->WaveFormatEx.nBlockAlign = (USHORT)(GH_AUDIO_DEFAULT_CHANNELS * (bits / 8u));
	outFmt->WaveFormatEx.nAvgBytesPerSec =
		GH_AUDIO_DEFAULT_RATE * outFmt->WaveFormatEx.nBlockAlign;
	outFmt->WaveFormatEx.cbSize = 0u;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveMiniport_Init(
	_In_ GH_COM_THIS This,
	_In_ PUNKNOWN UnknownAdapter,
	_In_ PRESOURCELIST ResourceList,
	_In_ PPORTWAVERT Port)
{
	PGH_WAVERT_MINIPORT mp = CONTAINING_RECORD(This, GH_WAVERT_MINIPORT, Iface);

	UNREFERENCED_PARAMETER(UnknownAdapter);
	UNREFERENCED_PARAMETER(ResourceList);

	if (!Port)
		return STATUS_INVALID_PARAMETER;

	Port->lpVtbl->AddRef((GH_COM_THIS)Port);
	mp->Port = Port;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveMiniport_NewStream(
	_In_ GH_COM_THIS This,
	_Out_ PMINIPORTWAVERTSTREAM *Stream,
	_In_ PPORTWAVERTSTREAM PortStream,
	_In_ ULONG Pin,
	_In_ BOOLEAN Capture,
	_In_ PKSDATAFORMAT DataFormat)
{
	PGH_WAVERT_MINIPORT mp = CONTAINING_RECORD(This, GH_WAVERT_MINIPORT, Iface);
	PGH_WAVERT_STREAM ws;
	PGH_AUDIO_STREAM audioStream;
	WAVEFORMATEX fmt;
	NTSTATUS status;

	UNREFERENCED_PARAMETER(Pin);

	if (!Stream || !PortStream || !DataFormat)
		return STATUS_INVALID_PARAMETER;
	if (Capture && !mp->Adapter->HasCapture)
		return STATUS_NOT_SUPPORTED;

	status = GhAudioExtractWaveFormat(DataFormat, &fmt);
	if (!NT_SUCCESS(status))
		return status;

	audioStream = Capture ? &mp->Adapter->Capture : &mp->Adapter->Playback;
	status = GhAudioConfigureFormat(mp->Adapter, audioStream, &fmt);
	if (!NT_SUCCESS(status))
		return status;

	ws = (PGH_WAVERT_STREAM)ExAllocatePool2(
		POOL_FLAG_NON_PAGED, sizeof(*ws), GHBUS_POOL_TAG_AUDIO);
	if (!ws)
		return STATUS_INSUFFICIENT_RESOURCES;

	RtlZeroMemory(ws, sizeof(*ws));
	ws->Iface.lpVtbl = &GhWaveStreamVtbl;
	ws->RefCount = 1;
	ws->Adapter = mp->Adapter;
	GhAudioAdapterAddRef(ws->Adapter);
	ws->Stream = audioStream;
	ws->PortStream = PortStream;
	PortStream->lpVtbl->AddRef((GH_COM_THIS)PortStream);

	*Stream = (PMINIPORTWAVERTSTREAM)&ws->Iface;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhWaveMiniport_GetDeviceDescription(
	_In_ GH_COM_THIS This,
	_Out_ PDEVICE_DESCRIPTION DeviceDescription)
{
	UNREFERENCED_PARAMETER(This);

	if (!DeviceDescription)
		return STATUS_INVALID_PARAMETER;

	RtlZeroMemory(DeviceDescription, sizeof(*DeviceDescription));
	DeviceDescription->Version = DEVICE_DESCRIPTION_VERSION;
	DeviceDescription->Master = TRUE;
	DeviceDescription->ScatterGather = TRUE;
	DeviceDescription->Dma32BitAddresses = TRUE;
	DeviceDescription->Dma64BitAddresses = TRUE;
	DeviceDescription->InterfaceType = Internal;
	DeviceDescription->MaximumLength = 128u * 1024u;
	return STATUS_SUCCESS;
}

static IMiniportWaveRTVtbl GhWaveMiniportVtbl = {
	GhWaveMiniport_QueryInterface,
	GhWaveMiniport_AddRef,
	GhWaveMiniport_Release,
	GhWaveMiniport_GetDescription,
	GhWaveMiniport_DataRangeIntersection,
	GhWaveMiniport_Init,
	GhWaveMiniport_NewStream,
	GhWaveMiniport_GetDeviceDescription,
};

/* ------------------------------------------------------------------------
 * Topology Filter Descriptor Tables & COM IMiniportTopology Implementation
 * ------------------------------------------------------------------------ */

static NTSTATUS NTAPI GhTopoVolumePropertyHandler(
	_In_ PPCPROPERTY_REQUEST PropertyRequest)
{
	PGH_TOPO_MINIPORT mp;
	KSPROPERTY prop;

	if (!PropertyRequest || !PropertyRequest->MajorTarget)
		return STATUS_INVALID_PARAMETER;

	mp = CONTAINING_RECORD(PropertyRequest->MajorTarget, GH_TOPO_MINIPORT, Iface);

	if ((PropertyRequest->Verb & KSPROPERTY_TYPE_BASICSUPPORT) != 0u) {
		typedef struct _GH_VOL_SUPPORT {
			KSPROPERTY_DESCRIPTION   Desc;
			KSPROPERTY_MEMBERSHEADER MembersHeader;
			KSPROPERTY_STEPPING_LONG Stepping;
		} GH_VOL_SUPPORT;

		if (PropertyRequest->ValueSize == 0u) {
			PropertyRequest->ValueSize = sizeof(GH_VOL_SUPPORT);
			return STATUS_BUFFER_OVERFLOW;
		}
		if (PropertyRequest->ValueSize >= sizeof(GH_VOL_SUPPORT) &&
		    PropertyRequest->Value) {
			GH_VOL_SUPPORT *sup = (GH_VOL_SUPPORT *)PropertyRequest->Value;

			RtlZeroMemory(sup, sizeof(*sup));
			sup->Desc.AccessFlags = KSPROPERTY_TYPE_GET | KSPROPERTY_TYPE_SET |
						KSPROPERTY_TYPE_BASICSUPPORT;
			sup->Desc.DescriptionSize = sizeof(GH_VOL_SUPPORT);
			sup->Desc.PropTypeSet.Set = GhGuidPropTypeGeneral;
			sup->Desc.PropTypeSet.Id = VT_I4;
			sup->Desc.MembersListCount = 1u;

			sup->MembersHeader.MembersFlags = KSPROPERTY_MEMBER_STEPPEDRANGES;
			sup->MembersHeader.MembersSize = sizeof(KSPROPERTY_STEPPING_LONG);
			sup->MembersHeader.MembersCount = 1u;
			sup->MembersHeader.Flags = KSPROPERTY_MEMBER_FLAG_BASICSUPPORT_UNIFORM;

			sup->Stepping.SteppingDelta = GH_AUDIO_DB_STEP;
			sup->Stepping.Bounds.SignedMinimum = GH_AUDIO_DB_MIN;
			sup->Stepping.Bounds.SignedMaximum = GH_AUDIO_DB_MAX;
			PropertyRequest->ValueSize = sizeof(GH_VOL_SUPPORT);
			return STATUS_SUCCESS;
		}
		if (PropertyRequest->ValueSize >= sizeof(ULONG) && PropertyRequest->Value) {
			*(PULONG)PropertyRequest->Value =
				KSPROPERTY_TYPE_GET | KSPROPERTY_TYPE_SET |
				KSPROPERTY_TYPE_BASICSUPPORT;
			PropertyRequest->ValueSize = sizeof(ULONG);
			return STATUS_SUCCESS;
		}
		return STATUS_BUFFER_TOO_SMALL;
	}

	RtlZeroMemory(&prop, sizeof(prop));
	prop.Set = GhGuidPropSetAudio;
	prop.Id = KSPROPERTY_AUDIO_VOLUMELEVEL;
	prop.Flags = PropertyRequest->Verb;
	return GhAudioMixerPropertyHandler(mp->Adapter, &prop,
					     PropertyRequest->Value,
					     &PropertyRequest->ValueSize);
}

static NTSTATUS NTAPI GhTopoMutePropertyHandler(
	_In_ PPCPROPERTY_REQUEST PropertyRequest)
{
	PGH_TOPO_MINIPORT mp;
	KSPROPERTY prop;

	if (!PropertyRequest || !PropertyRequest->MajorTarget)
		return STATUS_INVALID_PARAMETER;

	mp = CONTAINING_RECORD(PropertyRequest->MajorTarget, GH_TOPO_MINIPORT, Iface);

	if ((PropertyRequest->Verb & KSPROPERTY_TYPE_BASICSUPPORT) != 0u) {
		if (PropertyRequest->ValueSize == 0u) {
			PropertyRequest->ValueSize = sizeof(KSPROPERTY_DESCRIPTION);
			return STATUS_BUFFER_OVERFLOW;
		}
		if (PropertyRequest->ValueSize >= sizeof(KSPROPERTY_DESCRIPTION) &&
		    PropertyRequest->Value) {
			PKSPROPERTY_DESCRIPTION desc =
				(PKSPROPERTY_DESCRIPTION)PropertyRequest->Value;

			RtlZeroMemory(desc, sizeof(*desc));
			desc->AccessFlags = KSPROPERTY_TYPE_GET | KSPROPERTY_TYPE_SET |
					    KSPROPERTY_TYPE_BASICSUPPORT;
			desc->DescriptionSize = sizeof(KSPROPERTY_DESCRIPTION);
			desc->PropTypeSet.Set = GhGuidPropTypeGeneral;
			desc->PropTypeSet.Id = VT_BOOL;
			desc->MembersListCount = 0u;
			PropertyRequest->ValueSize = sizeof(KSPROPERTY_DESCRIPTION);
			return STATUS_SUCCESS;
		}
		if (PropertyRequest->ValueSize >= sizeof(ULONG) && PropertyRequest->Value) {
			*(PULONG)PropertyRequest->Value =
				KSPROPERTY_TYPE_GET | KSPROPERTY_TYPE_SET |
				KSPROPERTY_TYPE_BASICSUPPORT;
			PropertyRequest->ValueSize = sizeof(ULONG);
			return STATUS_SUCCESS;
		}
		return STATUS_BUFFER_TOO_SMALL;
	}

	RtlZeroMemory(&prop, sizeof(prop));
	prop.Set = GhGuidPropSetAudio;
	prop.Id = KSPROPERTY_AUDIO_MUTE;
	prop.Flags = PropertyRequest->Verb;
	return GhAudioMixerPropertyHandler(mp->Adapter, &prop,
					     PropertyRequest->Value,
					     &PropertyRequest->ValueSize);
}

static const PCPROPERTY_ITEM GhTopoVolumeProps[] = {
	{
		&GhGuidPropSetAudio,
		KSPROPERTY_AUDIO_VOLUMELEVEL,
		PCPROPERTY_ITEM_FLAG_GET | PCPROPERTY_ITEM_FLAG_SET |
			PCPROPERTY_ITEM_FLAG_BASICSUPPORT,
		GhTopoVolumePropertyHandler
	}
};

static const PCPROPERTY_ITEM GhTopoMuteProps[] = {
	{
		&GhGuidPropSetAudio,
		KSPROPERTY_AUDIO_MUTE,
		PCPROPERTY_ITEM_FLAG_GET | PCPROPERTY_ITEM_FLAG_SET |
			PCPROPERTY_ITEM_FLAG_BASICSUPPORT,
		GhTopoMutePropertyHandler
	}
};

static const PCAUTOMATION_TABLE GhTopoVolumeAutomation = {
	sizeof(PCPROPERTY_ITEM), ARRAYSIZE(GhTopoVolumeProps), GhTopoVolumeProps,
	0u, 0u, NULL,
	0u, 0u, NULL,
	0u
};

static const PCAUTOMATION_TABLE GhTopoMuteAutomation = {
	sizeof(PCPROPERTY_ITEM), ARRAYSIZE(GhTopoMuteProps), GhTopoMuteProps,
	0u, 0u, NULL,
	0u, 0u, NULL,
	0u
};

static const PCPIN_DESCRIPTOR GhTopoPinsFull[] = {
	/* Pin 0: Render bridge input <- WaveRT */
	{
		0u, 0u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveBridgeRanges), GhWaveBridgeRanges,
			KSPIN_DATAFLOW_IN,
			KSPIN_COMMUNICATION_NONE,
			&GhGuidCategoryAudio,
			NULL,
			{ 0 }
		}
	},
	/* Pin 1: Speaker physical output */
	{
		0u, 0u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveBridgeRanges), GhWaveBridgeRanges,
			KSPIN_DATAFLOW_OUT,
			KSPIN_COMMUNICATION_NONE,
			&GhGuidNodeSpeaker,
			NULL,
			{ 0 }
		}
	},
	/* Pin 2: Microphone physical input */
	{
		0u, 0u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveBridgeRanges), GhWaveBridgeRanges,
			KSPIN_DATAFLOW_IN,
			KSPIN_COMMUNICATION_NONE,
			&GhGuidNodeMicrophone,
			NULL,
			{ 0 }
		}
	},
	/* Pin 3: Capture bridge output -> WaveRT */
	{
		0u, 0u, 0u,
		NULL,
		{
			0u, NULL,
			0u, NULL,
			ARRAYSIZE(GhWaveBridgeRanges), GhWaveBridgeRanges,
			KSPIN_DATAFLOW_OUT,
			KSPIN_COMMUNICATION_NONE,
			&GhGuidCategoryAudio,
			NULL,
			{ 0 }
		}
	},
};

static const PCNODE_DESCRIPTOR GhTopoNodes[] = {
	{ 0u, &GhTopoVolumeAutomation, &GhGuidNodeVolume, NULL },
	{ 0u, &GhTopoMuteAutomation,   &GhGuidNodeMute,   NULL },
};

static const PCCONNECTION_DESCRIPTOR GhTopoConnsFull[] = {
	{ PCFILTER_NODE,        GH_TOPO_PIN_RENDER_BRIDGE, GH_TOPO_NODE_VOLUME, 1u },
	{ GH_TOPO_NODE_VOLUME, 0u,                         GH_TOPO_NODE_MUTE,   1u },
	{ GH_TOPO_NODE_MUTE,   0u,                         PCFILTER_NODE, GH_TOPO_PIN_SPEAKER },
	{ PCFILTER_NODE,        GH_TOPO_PIN_MIC,           PCFILTER_NODE, GH_TOPO_PIN_CAPTURE_BRIDGE },
};

static const GUID GhTopoCategories[] = {
	GH_GUID_INIT(STATIC_KSCATEGORY_AUDIO),
	GH_GUID_INIT(STATIC_KSCATEGORY_TOPOLOGY),
};

static PCFILTER_DESCRIPTOR GhTopoFilterDescRenderOnly = {
	0u,
	NULL,
	sizeof(PCPIN_DESCRIPTOR),
	2u,
	GhTopoPinsFull,
	sizeof(PCNODE_DESCRIPTOR),
	ARRAYSIZE(GhTopoNodes),
	GhTopoNodes,
	3u,
	GhTopoConnsFull,
	ARRAYSIZE(GhTopoCategories),
	GhTopoCategories
};

static PCFILTER_DESCRIPTOR GhTopoFilterDescFull = {
	0u,
	NULL,
	sizeof(PCPIN_DESCRIPTOR),
	ARRAYSIZE(GhTopoPinsFull),
	GhTopoPinsFull,
	sizeof(PCNODE_DESCRIPTOR),
	ARRAYSIZE(GhTopoNodes),
	GhTopoNodes,
	ARRAYSIZE(GhTopoConnsFull),
	GhTopoConnsFull,
	ARRAYSIZE(GhTopoCategories),
	GhTopoCategories
};

static NTSTATUS STDMETHODCALLTYPE GhTopoMiniport_QueryInterface(
	_In_ GH_COM_THIS This,
	_In_ REFIID InterfaceId,
	_COM_Outptr_ PVOID *Object)
{
	IMiniportTopology *iface = (IMiniportTopology *)This;

	if (!Object)
		return STATUS_INVALID_PARAMETER;

	if (IsEqualGUID(InterfaceId, &IID_IUnknown) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniport) ||
	    IsEqualGUID(InterfaceId, &IID_IMiniportTopology)) {
		iface->lpVtbl->AddRef(This);
		*Object = iface;
		return STATUS_SUCCESS;
	}

	*Object = NULL;
	return STATUS_INVALID_PARAMETER;
}

static ULONG STDMETHODCALLTYPE GhTopoMiniport_AddRef(_In_ GH_COM_THIS This)
{
	PGH_TOPO_MINIPORT mp = CONTAINING_RECORD(This, GH_TOPO_MINIPORT, Iface);

	return (ULONG)InterlockedIncrement(&mp->RefCount);
}

static ULONG STDMETHODCALLTYPE GhTopoMiniport_Release(_In_ GH_COM_THIS This)
{
	PGH_TOPO_MINIPORT mp = CONTAINING_RECORD(This, GH_TOPO_MINIPORT, Iface);
	LONG count = InterlockedDecrement(&mp->RefCount);

	if (count == 0) {
		if (mp->Port) {
			mp->Port->lpVtbl->Release((GH_COM_THIS)mp->Port);
			mp->Port = NULL;
		}
		if (mp->Adapter) {
			GhAudioAdapterRelease(mp->Adapter);
			mp->Adapter = NULL;
		}
		ExFreePoolWithTag(mp, GHBUS_POOL_TAG_AUDIO);
	}
	return (ULONG)count;
}

static NTSTATUS STDMETHODCALLTYPE GhTopoMiniport_GetDescription(
	_In_ GH_COM_THIS This,
	_Out_ PPCFILTER_DESCRIPTOR *Description)
{
	PGH_TOPO_MINIPORT mp = CONTAINING_RECORD(This, GH_TOPO_MINIPORT, Iface);

	if (!Description)
		return STATUS_INVALID_PARAMETER;

	*Description = mp->Adapter->HasCapture
			       ? &GhTopoFilterDescFull
			       : &GhTopoFilterDescRenderOnly;
	return STATUS_SUCCESS;
}

static NTSTATUS STDMETHODCALLTYPE GhTopoMiniport_DataRangeIntersection(
	_In_ GH_COM_THIS This,
	_In_ ULONG PinId,
	_In_ PKSDATARANGE DataRange,
	_In_ PKSDATARANGE MatchingDataRange,
	_In_ ULONG OutputBufferLength,
	_Out_writes_bytes_to_opt_(OutputBufferLength, *ResultantFormatLength) PVOID ResultantFormat,
	_Out_ PULONG ResultantFormatLength)
{
	UNREFERENCED_PARAMETER(This);
	UNREFERENCED_PARAMETER(PinId);
	UNREFERENCED_PARAMETER(DataRange);
	UNREFERENCED_PARAMETER(MatchingDataRange);
	UNREFERENCED_PARAMETER(OutputBufferLength);
	UNREFERENCED_PARAMETER(ResultantFormat);
	UNREFERENCED_PARAMETER(ResultantFormatLength);

	return STATUS_NOT_IMPLEMENTED;
}

static NTSTATUS STDMETHODCALLTYPE GhTopoMiniport_Init(
	_In_ GH_COM_THIS This,
	_In_ PUNKNOWN UnknownAdapter,
	_In_ PRESOURCELIST ResourceList,
	_In_ PPORTTOPOLOGY Port)
{
	PGH_TOPO_MINIPORT mp = CONTAINING_RECORD(This, GH_TOPO_MINIPORT, Iface);

	UNREFERENCED_PARAMETER(UnknownAdapter);
	UNREFERENCED_PARAMETER(ResourceList);

	if (!Port)
		return STATUS_INVALID_PARAMETER;

	Port->lpVtbl->AddRef((GH_COM_THIS)Port);
	mp->Port = Port;
	return STATUS_SUCCESS;
}

static IMiniportTopologyVtbl GhTopoMiniportVtbl = {
	GhTopoMiniport_QueryInterface,
	GhTopoMiniport_AddRef,
	GhTopoMiniport_Release,
	GhTopoMiniport_GetDescription,
	GhTopoMiniport_DataRangeIntersection,
	GhTopoMiniport_Init,
};
