// SPDX-License-Identifier: MIT
//
// The monitor feed of ruxnumd.dll: one record a process and API, the
// section Local\KosmodromFeed-PID-API, which the driver alone writes and
// Kosmodrom's Monitor page reads (guest/drivers/windows-pvg/kosm_monitor_feed.h). It is
// opened at the first picture shown or the first note, so a process that
// only asks the adapter makes none. A record that cannot be opened, or a
// process with KOSM_MONITOR=0, is no record: every call after is a load
// and a return. Nothing here logs, touches a file or waits on anything but
// the record's own lock.

#define KOSM_FEED_WRITER
#include "umd.h"
#include "umd_monitor.h"

#ifndef RUXNUMD_VERSION
#define RUXNUMD_VERSION	""
#endif

static struct monitor {
	INIT_ONCE once;
	struct kosm_feed *feed;
	LONG ready;
	UINT interface_version;
} monitors[KOSM_FEED_API_LAST + 1];

static BOOL CALLBACK open_feed(INIT_ONCE *once, void *arg, void **context)
{
	UINT api = (UINT)(ULONG_PTR)arg;
	struct monitor *m = &monitors[api];
	UINT version = __atomic_load_n(&m->interface_version, __ATOMIC_RELAXED);
	char driver[32], detail[32];

	UNREFERENCED_PARAMETER(once);
	UNREFERENCED_PARAMETER(context);
	umd_sformat(driver, sizeof(driver), "ruxnumd %s", UMD_S(RUXNUMD_VERSION));
	detail[0] = 0;
	if (version)
		umd_sformat(detail, sizeof(detail), "DDI %u.%u", (ULONG64)(version >> 16),
			    (ULONG64)(version & 0xffff));
	m->feed = kosm_feed_open(api, driver, detail);
	__atomic_store_n(&m->ready, 1, __ATOMIC_RELEASE);
	return TRUE;
}

static struct kosm_feed *feed_of(UINT api)
{
	struct monitor *m;

	if (!api || api > KOSM_FEED_API_LAST)
		return NULL;
	m = &monitors[api];
	if (!__atomic_load_n(&m->ready, __ATOMIC_ACQUIRE))
		InitOnceExecuteOnce(&m->once, open_feed, (void *)(ULONG_PTR)api, NULL);
	return m->feed;
}

void umd_monitor_device(UINT api, UINT interface_version)
{
	if (api && api <= KOSM_FEED_API_LAST)
		__atomic_store_n(&monitors[api].interface_version, interface_version, __ATOMIC_RELAXED);
}

void umd_monitor_shown(UINT api, UINT width, UINT height, UINT flip_interval)
{
	// The record keeps the sync interval + 1; a tearing present is one
	// at interval 0.
	UINT interval = flip_interval == DXGI_DDI_FLIP_INTERVAL_IMMEDIATE_ALLOW_TEARING ? 0 : flip_interval;

	kosm_feed_shown(feed_of(api), width, height, interval + 1);
}

void umd_monitor_note(UINT api, UINT kind, const char *name)
{
	kosm_feed_note(feed_of(api), kind, name);
}
