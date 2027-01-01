// SPDX-License-Identifier: GPL-2.0-only OR MIT
//
// Light TraceLogging ETW provider for Kosmodrom kernel region lifetime
// (KosmRegionCreate / KosmRegionFree). Registered in DriverEntry and
// unregistered in unload (and on DriverEntry failure). When no ETW session
// listens, TraceLoggingWrite short-circuits on a single level check without
// building descriptors or calling into ETW.

#include "pvg_kosm.h"
#include <TraceLoggingProvider.h>

#define KOSM_ETW_LEVEL_INFO		4u
#define KOSM_ETW_OPCODE_CREATE		1u
#define KOSM_ETW_OPCODE_FREE		2u
#define KOSM_ETW_KEYWORD_REGION		0x1ULL

// Provider name: Guesthouse.Ruxnwddm.Kosm
// TraceLogging v5 GUID: {BE858204-B66A-560D-6764-0A25CB3FFF8D}
TRACELOGGING_DEFINE_PROVIDER(
	g_ruxnwddm_kosm_etw,
	"Guesthouse.Ruxnwddm.Kosm",
	(0xbe858204, 0xb66a, 0x560d, 0x67, 0x64, 0x0a, 0x25, 0xcb, 0x3f, 0xff, 0x8d));

static BOOLEAN g_ruxnwddm_kosm_etw_registered;

void ruxnwddm_kosm_etw_register(void)
{
	NTSTATUS status;

	if (g_ruxnwddm_kosm_etw_registered)
		return;
	status = TraceLoggingRegister(g_ruxnwddm_kosm_etw);
	if (NT_SUCCESS(status)) {
		g_ruxnwddm_kosm_etw_registered = TRUE;
	} else {
		ruxnwddm_record_ulong(L"KosmEtwRegisterStatus", (ULONG)status);
	}
}

void ruxnwddm_kosm_etw_unregister(void)
{
	if (!g_ruxnwddm_kosm_etw_registered)
		return;
	g_ruxnwddm_kosm_etw_registered = FALSE;
	TraceLoggingUnregister(g_ruxnwddm_kosm_etw);
}

// Payload field order is part of the consumer binary contract (28 packed bytes):
// pid(u32), open_serial(u32), serial(u32), size(u64), kind(u32), flags(u32).
void kosm_etw_region_create(ULONG pid, ULONG open_serial, ULONG serial,
			    ULONG64 size, ULONG kind, ULONG flags)
{
	if (!g_ruxnwddm_kosm_etw_registered)
		return;
	TraceLoggingWrite(
		g_ruxnwddm_kosm_etw,
		"KosmRegionCreate",
		TraceLoggingLevel(KOSM_ETW_LEVEL_INFO),
		TraceLoggingOpcode(KOSM_ETW_OPCODE_CREATE),
		TraceLoggingKeyword(KOSM_ETW_KEYWORD_REGION),
		TraceLoggingUInt32(pid, "pid"),
		TraceLoggingUInt32(open_serial, "open_serial"),
		TraceLoggingUInt32(serial, "serial"),
		TraceLoggingUInt64(size, "size"),
		TraceLoggingUInt32(kind, "kind"),
		TraceLoggingUInt32(flags, "flags"));
}

void kosm_etw_region_free(ULONG pid, ULONG open_serial, ULONG serial,
			  ULONG64 size, ULONG kind, ULONG flags)
{
	if (!g_ruxnwddm_kosm_etw_registered)
		return;
	TraceLoggingWrite(
		g_ruxnwddm_kosm_etw,
		"KosmRegionFree",
		TraceLoggingLevel(KOSM_ETW_LEVEL_INFO),
		TraceLoggingOpcode(KOSM_ETW_OPCODE_FREE),
		TraceLoggingKeyword(KOSM_ETW_KEYWORD_REGION),
		TraceLoggingUInt32(pid, "pid"),
		TraceLoggingUInt32(open_serial, "open_serial"),
		TraceLoggingUInt32(serial, "serial"),
		TraceLoggingUInt64(size, "size"),
		TraceLoggingUInt32(kind, "kind"),
		TraceLoggingUInt32(flags, "flags"));
}
