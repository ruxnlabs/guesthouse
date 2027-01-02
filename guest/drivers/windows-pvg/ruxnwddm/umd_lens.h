// SPDX-License-Identifier: MIT
// Shared by ruxnumd (no CRT) and winemetal. Each DLL owns its registration.
#ifndef RUXN_UMD_LENS_H
#define RUXN_UMD_LENS_H
#include <windows.h>

enum lens_fault_kind {
	LENS_LEFT_OUT = 1,
	LENS_STAND_IN,
	LENS_CALL_FAILED,
	LENS_DEVICE_LOST,
	LENS_PIPELINE_FAILED,
	LENS_UNSUPPORTED,
	LENS_DXMT_ERROR,
};

#define LENS_LIGHT 1u
#define LENS_DEEP  2u
extern ULONG lens_keywords;

static inline BOOL lens_enabled(ULONG keyword)
{
	return (__atomic_load_n(&lens_keywords, __ATOMIC_RELAXED) & keyword) != 0;
}

// The user-mode driver has no C runtime.
static inline BOOL lens_starts(const char *text, const char *prefix)
{
	while (*prefix)
		if (*text++ != *prefix++)
			return FALSE;
	return TRUE;
}

void lens_register(void);
void lens_unregister(BOOL exiting);
void lens_flush_faults(BOOL all);
void umd_flush_faults(BOOL all);
void umd_lens_device(BOOL opening);
void lens_fault(unsigned kind, const void *place, const char *detail);
#define LENS_FAULT(kind, text) do { \
	static char site; \
	if (lens_enabled(LENS_LIGHT)) lens_fault(kind, &site, text); \
} while (0)

// Taken on the presenting thread. D3D11's encoder can still be working on
// this frame when Present returns, so winemetal takes a copy before Flush1.
struct lens_present {
	ULONG64 frame, token, qpc;
	ULONG tid;
};

void lens_begin(struct lens_present *p, ULONG64 token);
void lens_writer(ULONG64 token, ULONG ctx, ULONG serial, ULONG64 commit);
void lens_present(const struct lens_present *p);
void umd_arm_present(HANDLE handle, const struct lens_present *p);
void lens_arm(HANDLE handle, const struct lens_present *p);
void lens_sync(HANDLE handle, ULONG id, ULONG64 value);
void lens_read(ULONG writer_ctx, ULONG writer_serial, ULONG writer_queue, ULONG64 writer_commit,
	       ULONG reader_ctx, ULONG reader_serial, ULONG64 reader_commit);
void umd_lens_error(const char *what, HRESULT hr);
#endif
