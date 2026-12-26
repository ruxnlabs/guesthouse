// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// The entries only the full (render and display) driver has: allocations,
// devices, contexts and processes, paging, submission and its fences,
// preemption and timeout recovery, flips and the vertical blank. Each is a
// thin entry into allocation.c, paging.c, render.c or flip.c; the entries
// both driver models share stay in driver.c, which fills this table's
// common part and calls ruxnwddm_fill_full for the rest.
//
// The set of entries, and the interface version 2.2 (2.3 would route flips
// through a multiplane-overlay entry this driver does not have), follow
// viogpu3d in utmapp/viogpu-wddm (driver.cpp: BSD-3-Clause, Copyright (C)
// 2019-2020 Red Hat, Inc.); the code is ours.

#include "ruxnwddm.h"

static NTSTATUS create_device(const HANDLE adapter, DXGKARG_CREATEDEVICE *args)
{
	NTSTATUS status = ruxnwddm_note(L"FailCreateDevice", ruxnwddm_create_device(adapter, args));

	// Item B's probe: device creation in the lab log, before its first present.
	ruxnwddm_klog_event(" ddi CreateDevice flags", args->Flags.Value, 0, 0, status);
	return status;
}

static NTSTATUS destroy_device(const HANDLE device)
{
	return ruxnwddm_destroy_device(device);
}

static NTSTATUS create_allocation(const HANDLE adapter, DXGKARG_CREATEALLOCATION *args)
{
	return ruxnwddm_note(L"FailCreateAllocation", ruxnwddm_create_allocation(adapter, args));
}

static NTSTATUS destroy_allocation(const HANDLE adapter, const DXGKARG_DESTROYALLOCATION *args)
{
	return ruxnwddm_destroy_allocation(adapter, args);
}

static NTSTATUS describe_allocation(const HANDLE adapter, DXGKARG_DESCRIBEALLOCATION *args)
{
	return ruxnwddm_note(L"FailDescribeAllocation", ruxnwddm_describe_allocation(adapter, args));
}

static NTSTATUS standard_allocation(const HANDLE adapter, DXGKARG_GETSTANDARDALLOCATIONDRIVERDATA *args)
{
	return ruxnwddm_note(L"FailStandardAllocation", ruxnwddm_standard_allocation(adapter, args));
}

static NTSTATUS open_allocation(const HANDLE device, const DXGKARG_OPENALLOCATION *args)
{
	return ruxnwddm_note(L"FailOpenAllocation", ruxnwddm_open_allocation(device, args));
}

static NTSTATUS close_allocation(const HANDLE device, const DXGKARG_CLOSEALLOCATION *args)
{
	return ruxnwddm_close_allocation(((RUXNWDDM_DEVICE *)device)->adapter, args);
}

static NTSTATUS build_paging_buffer(const HANDLE adapter, DXGKARG_BUILDPAGINGBUFFER *args)
{
	return ruxnwddm_note(L"FailPaging", ruxnwddm_build_paging_buffer(adapter, args));
}

static NTSTATUS create_context(const HANDLE device, DXGKARG_CREATECONTEXT *args)
{
	return ruxnwddm_note(L"FailCreateContext", ruxnwddm_create_context(device, args));
}

static NTSTATUS destroy_context(const HANDLE context)
{
	return ruxnwddm_destroy_context(context);
}

static NTSTATUS create_process(PVOID adapter, DXGKARG_CREATEPROCESS *args)
{
	return ruxnwddm_create_process(adapter, args);
}

static NTSTATUS destroy_process(PVOID adapter, HANDLE process)
{
	return ruxnwddm_destroy_process(adapter, process);
}

// The page tables are bookkeeping (caps.c): a context's root is noted by
// nobody.
static void set_root_page_table(const HANDLE adapter, const DXGKARG_SETROOTPAGETABLE *args)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(args);
}

static SIZE_T root_page_table_size(const HANDLE adapter, DXGKARG_GETROOTPAGETABLESIZE *args)
{
	UNREFERENCED_PARAMETER(adapter);
	return ruxnwddm_root_page_table_size(args);
}

// Command buffers of the older path: nothing to translate or patch, as
// nothing in them runs yet.
static NTSTATUS render(const HANDLE context, DXGKARG_RENDER *args)
{
	UNREFERENCED_PARAMETER(context);
	UNREFERENCED_PARAMETER(args);
	return STATUS_SUCCESS;
}

// Kernel presents are counted by kind, with the flags of the first ones
// recorded, so a run shows how the compositor hands its frames over: flips
// of a primary, or copies (blts) into one. A blt's two ends are noted for
// the user-mode driver's copy (blt_present.c).
static NTSTATUS present(const HANDLE context, DXGKARG_PRESENT *args)
{
	RUXNWDDM_CONTEXT *ctx = context;
	RUXNWDDM_ADAPTER *a;
	const RUXNWDDM_ALLOCATION *src = NULL, *dst = NULL;
	LONG64 n;

	if (!ctx || !ctx->device || !(a = ctx->device->adapter))
		return STATUS_SUCCESS;
	n = InterlockedIncrement64(&a->counts.presents);
	if (args->Flags.Flip)
		InterlockedIncrement64(&a->counts.present_flips);
	if (args->Flags.Blt)
		InterlockedIncrement64(&a->counts.present_blts);
	// A WDDM 2 driver with a GPU MMU is handed pAllocationInfo, not the
	// older pAllocationList, whose entries are of another size (runs rn41
	// to rn49: no blt destination was ever found). Its element 0 is always
	// empty, the source is element 1 and the destination element 2
	// (d3dkmddi.h's DXGK_PRESENT_SOURCE_INDEX and _DESTINATION_INDEX), each
	// NULL when there is none; NumSrcAllocations and NumDstAllocations are
	// for linked adapters and are 0 here (run rn50 read element 0 and only
	// when they were not, so it found nothing).
	if (args->Flags.Blt && args->pAllocationInfo) {
		src = args->pAllocationInfo[DXGK_PRESENT_SOURCE_INDEX].hDeviceSpecificAllocation;
		dst = args->pAllocationInfo[DXGK_PRESENT_DESTINATION_INDEX].hDeviceSpecificAllocation;
		if (src && src->info.magic != RUXNWDDM_UMD_MAGIC)
			src = NULL;
		if (dst && dst->info.magic != RUXNWDDM_UMD_MAGIC)
			dst = NULL;
	}
	if (dst && (dst->info.flags & RUXNWDDM_ALLOC_PRIMARY))
		InterlockedIncrement64(&a->counts.present_to_primary);
	// What the first blts carry.
	if (args->Flags.Blt && InterlockedIncrement(&a->blt_dests.seen) <= 4) {
		ruxnwddm_record_ulong(L"BltSources", args->NumSrcAllocations);
		ruxnwddm_record_ulong(L"BltDestinations", args->NumDstAllocations);
		ruxnwddm_record_ulong(L"BltHasSrc", src != NULL);
		ruxnwddm_record_ulong(L"BltHasDst", dst != NULL);
		ruxnwddm_record_ulong(L"BltDstRects", args->SubRectCnt);
		ruxnwddm_record_ulong64(L"BltSrcRect", (ULONG64)(args->SrcRect.right - args->SrcRect.left) << 32 |
						       (ULONG)(args->SrcRect.bottom - args->SrcRect.top));
		ruxnwddm_record_ulong64(L"BltDstRect", (ULONG64)(args->DstRect.right - args->DstRect.left) << 32 |
						       (ULONG)(args->DstRect.bottom - args->DstRect.top));
	}
	// Where a blt went, for the user-mode driver's copy, and the copy
	// into a target only the CPU reads (blt_present.c).
	if (src && dst) {
		ruxnwddm_blt_note(a, src, dst, &args->SrcRect, &args->DstRect);
		ruxnwddm_blt_fill(a, src, dst, args);
	}
	if (n <= 4)
		ruxnwddm_record_ulong(n == 1 ? L"PresentFlags1" : L"PresentFlagsLater", args->Flags.Value);
	return STATUS_SUCCESS;
}

static NTSTATUS patch(const HANDLE adapter, const DXGKARG_PATCH *args)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(args);
	return STATUS_SUCCESS;
}

static NTSTATUS submit_command(const HANDLE adapter, const DXGKARG_SUBMITCOMMAND *args)
{
	return ruxnwddm_submit(adapter, args);
}

static NTSTATUS submit_command_virtual(const HANDLE adapter, const DXGKARG_SUBMITCOMMANDVIRTUAL *args)
{
	return ruxnwddm_submit_virtual(adapter, args);
}

static NTSTATUS preempt_command(const HANDLE adapter, const DXGKARG_PREEMPTCOMMAND *args)
{
	return ruxnwddm_preempt(adapter, args);
}

static NTSTATUS query_current_fence(const HANDLE adapter, DXGKARG_QUERYCURRENTFENCE *args)
{
	return ruxnwddm_query_current_fence(adapter, args);
}

// Wake any Kosmodrom waiters and schedule reap on TDR timeout recovery.
static NTSTATUS reset_from_timeout(const HANDLE adapter)
{
	ruxnwddm_record_count(L"ResetFromTimeout");
	kosm_wake_stuck_contexts(adapter);
	return STATUS_SUCCESS;
}

static NTSTATUS restart_from_timeout(const HANDLE adapter)
{
	UNREFERENCED_PARAMETER(adapter);
	return STATUS_SUCCESS;
}

static NTSTATUS collect_debug_info(const HANDLE adapter, const DXGKARG_COLLECTDBGINFO *args)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(args);
	return STATUS_SUCCESS;
}

static NTSTATUS cancel_command(const HANDLE adapter, const DXGKARG_CANCELCOMMAND *args)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(args);
	return STATUS_SUCCESS;
}

static NTSTATUS query_engine_status(const HANDLE adapter, DXGKARG_QUERYENGINESTATUS *args)
{
	return ruxnwddm_query_engine_status(adapter, args);
}

static NTSTATUS reset_engine(const HANDLE adapter, DXGKARG_RESETENGINE *args)
{
	return ruxnwddm_reset_engine(adapter, args);
}

static NTSTATUS node_metadata(const HANDLE adapter, UINT node, DXGKARG_GETNODEMETADATA *args)
{
	UNREFERENCED_PARAMETER(adapter);
	return ruxnwddm_node_metadata(node, args);
}

static NTSTATUS calibrate_gpu_clock(const HANDLE adapter, UINT32 node, UINT32 engine,
				    DXGKARG_CALIBRATEGPUCLOCK *args)
{
	UNREFERENCED_PARAMETER(node);
	UNREFERENCED_PARAMETER(engine);
	return ruxnwddm_calibrate_clock((RUXNWDDM_ADAPTER *)adapter, args);
}

static void set_stable_power_state(const HANDLE adapter, const DXGKARG_SETSTABLEPOWERSTATE *args)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(args);
}

static NTSTATUS set_source_address(const HANDLE adapter, const DXGKARG_SETVIDPNSOURCEADDRESS *args)
{
	return ruxnwddm_set_source_address(adapter, args);
}

// During a color mode change VidSch flushes the old primary through the
// overlay DDI even when the adapter advertises no overlay planes.
static NTSTATUS disable_overlay_planes(const HANDLE adapter,
	const DXGKARG_SETVIDPNSOURCEADDRESSWITHMULTIPLANEOVERLAY *args)
{
	DXGKARG_SETVIDPNSOURCEADDRESS flip = {0};

	if (args->PlaneCount && !args->pPlanes)
		return STATUS_INVALID_PARAMETER;
	for (UINT i = 0; i < args->PlaneCount; i++) {
		if (args->pPlanes[i].Enabled)
			return STATUS_NOT_SUPPORTED;
	}
	flip.VidPnSourceId = args->VidPnSourceId;
	flip.Flags = args->Flags;
	return ruxnwddm_set_source_address(adapter, &flip);
}

static NTSTATUS control_interrupt(const HANDLE adapter, const DXGK_INTERRUPT_TYPE type, BOOLEAN enable)
{
	NTSTATUS status = ruxnwddm_control_interrupt(adapter, type, enable);

	ruxnwddm_klog_event(" ddi ControlInterrupt type,enable", type, enable, 0, status);
	return status;
}

static NTSTATUS get_scan_line(const HANDLE adapter, DXGKARG_GETSCANLINE *args)
{
	return ruxnwddm_get_scan_line(adapter, args);
}

static NTSTATUS exchange_pre_start_info(const HANDLE adapter, DXGK_PRE_START_INFO *args)
{
	UNREFERENCED_PARAMETER(adapter);
	args->Output = 0;
	return STATUS_SUCCESS;
}

static NTSTATUS control_mode_behavior(const HANDLE adapter, DXGKARG_CONTROLMODEBEHAVIOR *args)
{
	UNREFERENCED_PARAMETER(adapter);
	ruxnwddm_record_count(L"ControlModeBehavior");
	args->Satisfied.Value = args->Request.Value;
	args->NotSatisfied.Value = 0;
	return STATUS_SUCCESS;
}

static NTSTATUS update_monitor_link_info(const HANDLE adapter, DXGKARG_UPDATEMONITORLINKINFO *args)
{
	BOOLEAN hdr;

	ruxnwddm_record_count(L"UpdateMonitorLinkInfo");
	if (args->VideoPresentTargetId != RUXNWDDM_TARGET_ID)
		return STATUS_INVALID_PARAMETER;
	hdr = kosm_hdr10_scanout(adapter);
	args->MonitorLinkInfo.Capabilities.Value = 0;
	args->MonitorLinkInfo.Capabilities.HighColorSpace = hdr;
	args->MonitorLinkInfo.Capabilities.WideColorSpace = hdr;
	args->MonitorLinkInfo.Capabilities.DynamicColorSpace = hdr;
	args->MonitorLinkInfo.Capabilities.DynamicBitsPerColorChannel = hdr;
	return STATUS_SUCCESS;
}

static NTSTATUS set_target_adjusted_colorimetry(const HANDLE adapter,
						D3DDDI_VIDEO_PRESENT_TARGET_ID target,
						DXGK_COLORIMETRY colorimetry)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(colorimetry);
	ruxnwddm_record_count(L"SetTargetColorimetry");
	if (target != RUXNWDDM_TARGET_ID)
		return STATUS_INVALID_PARAMETER;
	return STATUS_SUCCESS;
}

static NTSTATUS set_target_adjusted_colorimetry2(const HANDLE adapter,
                                                 DXGKARG_SETTARGETADJUSTEDCOLORIMETRY2 *args)
{
	return set_target_adjusted_colorimetry(adapter, args->TargetId, args->AdjustedColorimetry);
}

static NTSTATUS set_target_gamma(const HANDLE adapter, const DXGKARG_SETTARGETGAMMA *args)
{
	UNREFERENCED_PARAMETER(adapter);
	if (args->TargetId != RUXNWDDM_TARGET_ID)
		return STATUS_INVALID_PARAMETER;
	return STATUS_SUCCESS;
}

static NTSTATUS set_target_content_type(const HANDLE adapter, const DXGKARG_SETTARGETCONTENTTYPE *args)
{
	UNREFERENCED_PARAMETER(adapter);
	if (args->TargetId != RUXNWDDM_TARGET_ID)
		return STATUS_INVALID_PARAMETER;
	return STATUS_SUCCESS;
}

static NTSTATUS set_target_analog_copy_protection(const HANDLE adapter,
						   const DXGKARG_SETTARGETANALOGCOPYPROTECTION *args)
{
	UNREFERENCED_PARAMETER(adapter);
	if (args->TargetId != RUXNWDDM_TARGET_ID)
		return STATUS_INVALID_PARAMETER;
	return STATUS_SUCCESS;
}

// WDK exposes DXGK_CONNECTION_STATUS / DXGK_DISPLAYDETECTCONTROLTYPE names only to C++.
#define RUXN_CONN_MONITOR_DISCONNECTED	8u
#define RUXN_CONN_MONITOR_CONNECTED	10u
#define RUXN_DDCT_POLLONE		1u
#define RUXN_DDCT_POLLALL		2u
#define RUXN_DDCT_ENABLEHPD		3u
#define RUXN_DDCT_DISABLEHPD		4u

void ruxnwddm_queue_connection_change(RUXNWDDM_ADAPTER *a, UCHAR status, BOOLEAN indicate)
{
	KIRQL irql;
	BOOLEAN queued = FALSE;

	KeAcquireSpinLock(&a->mode_lock, &irql);
	if ((UCHAR)(a->conn_tail - a->conn_head) < RTL_NUMBER_OF(a->conn_queue)) {
		a->conn_queue[a->conn_tail & (RTL_NUMBER_OF(a->conn_queue) - 1u)] = status;
		a->conn_tail++;
		a->conn_reported = status;
		queued = TRUE;
	}
	KeReleaseSpinLock(&a->mode_lock, irql);
	if (queued && indicate && a->dxgk.DxgkCbIndicateConnectorChange)
		a->dxgk.DxgkCbIndicateConnectorChange(a->dxgk.DeviceHandle);
}

static NTSTATUS display_detect_control(const HANDLE adapter,
					  const DXGKARG_DISPLAYDETECTCONTROL *args)
{
	RUXNWDDM_ADAPTER *a = (RUXNWDDM_ADAPTER *)adapter;
	UCHAR cur;
	KIRQL irql;
	BOOLEAN need_queue = FALSE;

	ruxnwddm_record_count(L"DisplayDetectControl");
	if (!args)
		return STATUS_INVALID_PARAMETER;
	switch (args->Type) {
	case RUXN_DDCT_POLLONE:
		if (args->TargetId != RUXNWDDM_TARGET_ID)
			return STATUS_INVALID_PARAMETER;
		/* fall through */
	case RUXN_DDCT_POLLALL:
		cur = (a->started && InterlockedCompareExchange(&a->hotplug_connected, 0, 0) != 0)
			? (UCHAR)RUXN_CONN_MONITOR_CONNECTED
			: (UCHAR)RUXN_CONN_MONITOR_DISCONNECTED;
		KeAcquireSpinLock(&a->mode_lock, &irql);
		need_queue = (a->conn_reported != cur);
		KeReleaseSpinLock(&a->mode_lock, irql);
		if (need_queue)
			ruxnwddm_queue_connection_change(a, cur, TRUE);
		return STATUS_SUCCESS;
	case RUXN_DDCT_ENABLEHPD:
		a->hpd_enabled = TRUE;
		cur = (a->started && InterlockedCompareExchange(&a->hotplug_connected, 0, 0) != 0)
			? (UCHAR)RUXN_CONN_MONITOR_CONNECTED
			: (UCHAR)RUXN_CONN_MONITOR_DISCONNECTED;
		KeAcquireSpinLock(&a->mode_lock, &irql);
		need_queue = (a->conn_reported != cur);
		KeReleaseSpinLock(&a->mode_lock, irql);
		if (need_queue)
			ruxnwddm_queue_connection_change(a, cur, TRUE);
		return STATUS_SUCCESS;
	case RUXN_DDCT_DISABLEHPD:
		a->hpd_enabled = FALSE;
		return STATUS_SUCCESS;
	default:
		return STATUS_INVALID_PARAMETER;
	}
}

static NTSTATUS query_connection_change(const HANDLE adapter,
					   DXGKARG_QUERYCONNECTIONCHANGE *args)
{
	RUXNWDDM_ADAPTER *a = (RUXNWDDM_ADAPTER *)adapter;
	UCHAR status = 0;
	ULONGLONG change_id = 0;
	KIRQL irql;

	ruxnwddm_record_count(L"QueryConnectionChange");
	if (!args)
		return STATUS_INVALID_PARAMETER;
	RtlZeroMemory(&args->ConnectionChange, sizeof(args->ConnectionChange));
	KeAcquireSpinLock(&a->mode_lock, &irql);
	if (a->conn_head != a->conn_tail) {
		status = a->conn_queue[a->conn_head & (RTL_NUMBER_OF(a->conn_queue) - 1u)];
		a->conn_head++;
		change_id = ++a->link_change_id;
	}
	KeReleaseSpinLock(&a->mode_lock, irql);
	if (!status)
		return STATUS_SUCCESS;
	args->ConnectionChange.ConnectionChangeId = change_id;
	args->ConnectionChange.TargetId = RUXNWDDM_TARGET_ID;
	args->ConnectionChange.ConnectionStatus = status;
	if (status == RUXN_CONN_MONITOR_CONNECTED)
		args->ConnectionChange.MonitorConnect.LinkTargetType = D3DKMDT_VOT_DISPLAYPORT_EXTERNAL;
	ruxnwddm_record_ulong(L"LastConnStatus", status);
	return STATUS_SUCCESS;
}

static NTSTATUS set_timings_from_vidpn(const HANDLE adapter, DXGKARG_SETTIMINGSFROMVIDPN *args)
{
	RUXNWDDM_ADAPTER *a = (RUXNWDDM_ADAPTER *)adapter;
	DXGKARG_COMMITVIDPN commit;
	UINT i;
	BOOLEAN pq = FALSE;
	NTSTATUS status;

	ruxnwddm_record_count(L"SetTimingsFromVidPn");
	if (args->pResultsFlags)
		args->pResultsFlags->Value = 0;
	for (i = 0; i < args->PathCount; i++) {
		DXGK_SET_TIMING_PATH_INFO *path = &args->pSetTimingPathInfo[i];

		if (path->VidPnTargetId == RUXNWDDM_TARGET_ID && path->Input.Active) {
			pq = ruxnwddm_hdr_timings
				? path->OutputWireColorSpace == D3DDDI_OUTPUT_WIRE_COLOR_SPACE_G2084_P2020
				: path->OutputColorSpace == D3DDDI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
			ruxnwddm_record_ulong(L"HdrWire", path->OutputWireColorSpace);
		}
		path->OutputFlags = 0;
		RtlZeroMemory(&path->TargetState, sizeof(path->TargetState));
		if (ruxnwddm_hdr_timings) {
			// WDK exposes the LinkConfigurationSucceeded enum name only to C++.
			ULONG signature = (path->SelectedWireFormat.Value << 1) ^ (path->OutputWireColorSpace << 8) ^ path->Input.Active;
			if (!a->link_change_id || path->Input.VidPnPathUpdates || signature != a->link_signature)
				++a->link_change_id;
			a->link_signature = signature;
			path->TargetState.TargetId = path->VidPnTargetId;
			path->TargetState.ConnectionChangeId = a->link_change_id;
			path->TargetState.ConnectionStatus = 14;
		}
		path->DiagnosticInfo = 0x00ffffffu;
	}
	if (!args->hFunctionalVidPn || (args->PathCount > 0 && !args->pSetTimingPathInfo[0].Input.Active)) {
		KIRQL irql;

		KeAcquireSpinLock(&a->mode_lock, &irql);
		a->mode_set = FALSE;
		InterlockedExchange(&a->output_pq, FALSE);
		KeReleaseSpinLock(&a->mode_lock, irql);
		return STATUS_SUCCESS;
	}
	RtlZeroMemory(&commit, sizeof(commit));
	commit.hFunctionalVidPn = args->hFunctionalVidPn;
	commit.AffectedVidPnSourceId = D3DDDI_ID_ALL;
	status = ruxnwddm_commit_vidpn(a, &commit);
	if (NT_SUCCESS(status))
		InterlockedExchange(&a->output_pq, pq);
	return status;
}

// This device has only the primary plane and does not scale it.
static NTSTATUS primary_plane_caps(const HANDLE adapter, DXGKARG_GETMULTIPLANEOVERLAYCAPS *args)
{
	UNREFERENCED_PARAMETER(adapter);
	if (args->VidPnSourceId != RUXNWDDM_SOURCE_ID)
		return STATUS_INVALID_PARAMETER;
	args->MaxPlanes = args->MaxRGBPlanes = 1;
	args->MaxYUVPlanes = 0;
	args->OverlayCaps.Value = 0;
	args->MaxStretchFactor = args->MaxShrinkFactor = 1.0f;
	return STATUS_SUCCESS;
}

// Mandatory companion to MPO3 caps: report 1:1 unscaled post-composition.
static NTSTATUS post_composition_caps(const HANDLE adapter, DXGKARG_GETPOSTCOMPOSITIONCAPS *args)
{
	UNREFERENCED_PARAMETER(adapter);
	if (args->VidPnSourceId != RUXNWDDM_SOURCE_ID)
		return STATUS_INVALID_PARAMETER;
	args->MaxStretchFactor = 1.0f;
	args->MaxShrinkFactor = 1.0f;
	return STATUS_SUCCESS;
}

// WDDM 2.4+ diagnostic reporting DDIs: advertise no custom diagnostic types.
static NTSTATUS query_diagnostic_types(IN_CONST_PVOID context,
				       INOUT_PDXGKARG_QUERYDIAGNOSTICTYPESSUPPORT args)
{
	UNREFERENCED_PARAMETER(context);
	if (!args)
		return STATUS_INVALID_PARAMETER;
	args->NoninvasiveTypes.Value = 0;
	args->InvasiveTypes.Value = 0;
	return STATUS_SUCCESS;
}

static NTSTATUS control_diagnostic_reporting(IN_CONST_PVOID context,
					     IN_PDXGKARG_CONTROLDIAGNOSTICREPORTING args)
{
	UNREFERENCED_PARAMETER(context);
	UNREFERENCED_PARAMETER(args);
	return STATUS_SUCCESS;
}

BOOLEAN ruxnwddm_hdr_timings;

void ruxnwddm_fill_full(DRIVER_INITIALIZATION_DATA *init)
{
	ruxnwddm_hdr_timings = ruxnwddm_record_read_default(L"KosmHdrTimings", 1) != 0;
	init->Version = DXGKDDI_INTERFACE_VERSION_WDDM2_2;
	if (ruxnwddm_hdr_timings) {
		init->Version = DXGKDDI_INTERFACE_VERSION_WDDM2_5;
		init->DxgkDdiSetTargetAdjustedColorimetry2 = set_target_adjusted_colorimetry2;
		init->DxgkDdiGetMultiPlaneOverlayCaps = primary_plane_caps;
		init->DxgkDdiGetPostCompositionCaps = post_composition_caps;
		init->DxgkDdiCheckMultiPlaneOverlaySupport3 = ruxnwddm_check_primary_plane;
		init->DxgkDdiSetVidPnSourceAddressWithMultiPlaneOverlay3 = ruxnwddm_set_mpo_primary;
		init->DxgkDdiSetVidPnSourceAddressWithMultiPlaneOverlay = disable_overlay_planes;
		init->DxgkDdiQueryDiagnosticTypesSupport = query_diagnostic_types;
		init->DxgkDdiControlDiagnosticReporting = control_diagnostic_reporting;
	} else {
		init->DxgkDdiSetTargetAdjustedColorimetry = set_target_adjusted_colorimetry;
	}
	init->DxgkDdiCreateDevice = create_device;
	init->DxgkDdiDestroyDevice = destroy_device;
	init->DxgkDdiCreateAllocation = create_allocation;
	init->DxgkDdiDestroyAllocation = destroy_allocation;
	init->DxgkDdiDescribeAllocation = describe_allocation;
	init->DxgkDdiGetStandardAllocationDriverData = standard_allocation;
	init->DxgkDdiOpenAllocation = open_allocation;
	init->DxgkDdiCloseAllocation = close_allocation;
	init->DxgkDdiBuildPagingBuffer = build_paging_buffer;
	init->DxgkDdiCreateContext = create_context;
	init->DxgkDdiDestroyContext = destroy_context;
	init->DxgkDdiCreateProcess = create_process;
	init->DxgkDdiDestroyProcess = destroy_process;
	init->DxgkDdiSetRootPageTable = set_root_page_table;
	init->DxgkDdiGetRootPageTableSize = root_page_table_size;
	init->DxgkDdiRender = render;
	init->DxgkDdiRenderKm = render;
	init->DxgkDdiPresent = present;
	init->DxgkDdiPatch = patch;
	init->DxgkDdiSubmitCommand = submit_command;
	init->DxgkDdiSubmitCommandVirtual = submit_command_virtual;
	init->DxgkDdiPreemptCommand = preempt_command;
	init->DxgkDdiQueryCurrentFence = query_current_fence;
	init->DxgkDdiResetFromTimeout = reset_from_timeout;
	init->DxgkDdiRestartFromTimeout = restart_from_timeout;
	init->DxgkDdiCollectDbgInfo = collect_debug_info;
	init->DxgkDdiCancelCommand = cancel_command;
	init->DxgkDdiQueryEngineStatus = query_engine_status;
	init->DxgkDdiResetEngine = reset_engine;
	init->DxgkDdiGetNodeMetadata = node_metadata;
	init->DxgkDdiCalibrateGpuClock = calibrate_gpu_clock;
	init->DxgkDdiSetStablePowerState = set_stable_power_state;
	init->DxgkDdiSetVidPnSourceAddress = set_source_address;
	init->DxgkDdiControlInterrupt = control_interrupt;
	init->DxgkDdiGetScanLine = get_scan_line;
	init->DxgkDdiExchangePreStartInfo = exchange_pre_start_info;
	init->DxgkDdiControlModeBehavior = control_mode_behavior;
	init->DxgkDdiUpdateMonitorLinkInfo = update_monitor_link_info;
	init->DxgkDdiSetTimingsFromVidPn = set_timings_from_vidpn;
	init->DxgkDdiSetTargetGamma = set_target_gamma;
	init->DxgkDdiSetTargetContentType = set_target_content_type;
	init->DxgkDdiSetTargetAnalogCopyProtection = set_target_analog_copy_protection;
	init->DxgkDdiDisplayDetectControl = display_detect_control;
	init->DxgkDdiQueryConnectionChange = query_connection_change;
}
