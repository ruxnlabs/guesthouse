// SPDX-License-Identifier: MIT
//
// Diagnostics of the Direct3D 12 driver, all off unless asked for:
//
//   RUXNUMD_LOG=<file>          every DDI call that fails (its name and
//                               HRESULT), every GetCaps question with our
//                               answer, every stub the runtime calls
//                               (umd12_stubs.c), the versions and feature
//                               level agreed, and each shader handed over:
//                               DXBC or DXIL, stage, size and hash.
//   RUXNUMD_SHADER_DUMP=<dir>   each shader's container, as the inner
//                               device gets it, written to <dir> as
//                               <hash>-<stage>_<major>_<minor>.dxbc, where
//                               dxc -dumpbin and airconv's CLI read it.
//
// With neither set the cost is one check of a flag per call.

#include "umd12.h"
#define FOURCC_DXIL	0x4c495844u	// "DXIL"
#define CAPS_DUMP_BYTES	48		// of an answer, in the log
#define DUMP_PATH_CHARS	MAX_PATH

// E_PENDING is MakeResident's "wait for the paging fence", not a failure.
HRESULT umd12_ret(const char *ddi, HRESULT hr)
{
	if (FAILED(hr) && hr != E_PENDING) {
		if (lens_enabled(LENS_LIGHT) &&
		    (lens_starts(ddi, "Create") || lens_starts(ddi, "OpenAdapter12") ||
		     lens_starts(ddi, "OpenHeapAndResource") || lens_starts(ddi, "MapHeap") ||
		     lens_starts(ddi, "MakeResident") || lens_starts(ddi, "ResetCommandList") ||
		     lens_starts(ddi, "SerializeLibrary") || lens_starts(ddi, "inner device: DLLs not loaded")))
			umd_lens_error(ddi, hr);
		umd_logf("umd12 FAIL %s hr=%x", UMD_S(ddi), (ULONG64)(ULONG)hr);
	}
	return hr;
}

// GetCaps: the type by name, the size asked, our HRESULT and the first
// bytes of the answer. SHADER_MODELS passes pointers inside its data, so
// its answer is logged by the caller.
void umd12_log_caps(const D3D12DDIARG_GETCAPS *args, HRESULT hr)
{
	static const char hex[] = "0123456789abcdef";
	char bytes[CAPS_DUMP_BYTES * 2 + 1];
	const UCHAR *data;
	UINT i, n = 0;

	if (!args || !umd_log_on())
		return;
	data = args->pData;
	if (data && args->Type != D3D12DDICAPS_TYPE_0011_SHADER_MODELS && SUCCEEDED(hr)) {
		for (i = 0; i < args->DataSize && i < CAPS_DUMP_BYTES; i++) {
			bytes[n++] = hex[data[i] >> 4];
			bytes[n++] = hex[data[i] & 0xf];
		}
	}
	bytes[n] = 0;
	umd_logf("umd12 GetCaps %s (%u) size %u info %X hr=%x data %s",
		 UMD_S(umd12_caps_name((UINT)args->Type)), (ULONG64)args->Type,
		 (ULONG64)args->DataSize, (ULONG64)(ULONG_PTR)args->pInfo, (ULONG64)(ULONG)hr,
		 UMD_S(bytes));
	if (FAILED(hr))
		umd_logf("umd12 GetCaps unhandled %s (%u)", UMD_S(umd12_caps_name((UINT)args->Type)),
			 (ULONG64)args->Type);
}

// FNV-1a, 64 bits: enough to tell shaders apart in a log and a folder.
static ULONG64 hash_bytes(const void *p, SIZE_T bytes)
{
	const UCHAR *b = p;
	ULONG64 h = 0xcbf29ce484222325ull;
	SIZE_T i;

	for (i = 0; i < bytes; i++) {
		h ^= b[i];
		h *= 0x100000001b3ull;
	}
	return h;
}

static const char *stage_name(UINT program_type)
{
	static const char *const names[] = { "ps", "vs", "gs", "hs", "ds", "cs", "lib" };

	if (program_type < ARRAYSIZE(names))
		return names[program_type];
	if (program_type == 13)
		return "ms";
	if (program_type == 14)
		return "as";
	return "unknown";
}

static INIT_ONCE dump_once = INIT_ONCE_STATIC_INIT;
static WCHAR dump_dir[DUMP_PATH_CHARS];
static BOOL dump_on;

static BOOL CALLBACK read_dump_dir(PINIT_ONCE once, PVOID param, PVOID *context)
{
	DWORD n;

	UNREFERENCED_PARAMETER(once);
	UNREFERENCED_PARAMETER(param);
	UNREFERENCED_PARAMETER(context);
	n = GetEnvironmentVariableW(L"RUXNUMD_SHADER_DUMP", dump_dir, DUMP_PATH_CHARS - 64);
	dump_on = n > 0 && n < DUMP_PATH_CHARS - 64;
	if (dump_on)
		CreateDirectoryW(dump_dir, NULL);
	return TRUE;
}

static void append_text(WCHAR *path, UINT *n, const char *text)
{
	while (*text && *n < DUMP_PATH_CHARS - 1)
		path[(*n)++] = (WCHAR)*text++;
}

// <dump dir>\<hash><suffix>, the bytes written as they are.
static void dump_file(ULONG64 hash, const char *suffix, const void *data, SIZE_T bytes)
{
	static const char hex[] = "0123456789abcdef";
	WCHAR path[DUMP_PATH_CHARS];
	char name[17];
	UINT n = 0, i;
	HANDLE f;
	DWORD written;

	for (i = 0; dump_dir[i] && n < DUMP_PATH_CHARS - 1; i++)
		path[n++] = dump_dir[i];
	if (n && path[n - 1] != L'\\')
		path[n++] = L'\\';
	for (i = 0; i < 16; i++)
		name[i] = hex[(hash >> (60 - 4 * i)) & 0xf];
	name[16] = 0;
	append_text(path, &n, name);
	append_text(path, &n, suffix);
	path[n] = 0;
	f = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return;
	WriteFile(f, data, (DWORD)bytes, &written, NULL);
	CloseHandle(f);
}

// <hash>-<stage>_<major>_<minor>.dxbc
static void dump_shader(ULONG64 hash, const char *stage, UINT major, UINT minor,
			const void *container, SIZE_T bytes)
{
	char suffix[24];
	UINT n = 0;

	suffix[n++] = '-';
	while (*stage && n < 8)
		suffix[n++] = *stage++;
	suffix[n++] = '_';
	suffix[n++] = (char)('0' + major % 10);
	suffix[n++] = '_';
	suffix[n++] = (char)('0' + minor % 10);
	suffix[n] = 0;
	umd_copy(suffix + n, ".dxbc", 6);
	dump_file(hash, suffix, container, bytes);
}

// A root signature as the inner device gets it (version 1.1, serialized):
// hashed always, so a failed pipeline names it; dumped as
// <hash>-rootsig.bin, which D3D12CreateVersionedRootSignatureDeserializer
// reads back offline.
ULONG64 umd12_note_rootsig(const void *blob, SIZE_T bytes)
{
	ULONG64 hash;

	InitOnceExecuteOnce(&dump_once, read_dump_dir, NULL, NULL);
	if (!blob)
		return 0;
	hash = hash_bytes(blob, bytes);
	if (dump_on)
		dump_file(hash, "-rootsig.bin", blob, bytes);
	return hash;
}

// A shader handed to CreateXxxShader: code is what the runtime passed
// (DXBC tokens, a DXIL program, or a whole container), container what the
// inner device gets.
ULONG64 umd12_note_shader(const char *ddi, const UINT *code, const void *container, SIZE_T bytes)
{
	const char *kind = "DXBC";
	SIZE_T code_bytes;
	UINT program_type, major, minor;
	ULONG64 hash;

	InitOnceExecuteOnce(&dump_once, read_dump_dir, NULL, NULL);
	if (!code)
		return 0;
	if (code[0] == UMD12_FOURCC_DXBC) {
		kind = "container";
		code_bytes = code[6];
		program_type = 0xffff;
		major = minor = 0;
	} else {
		program_type = code[0] >> 16;
		major = (code[0] >> 4) & 0xf;
		minor = code[0] & 0xf;
		code_bytes = (SIZE_T)code[1] * sizeof(UINT);
		if (major >= 6 && code_bytes >= 24 && code[2] == FOURCC_DXIL)
			kind = "DXIL";
	}
	// Hashed always: a failed pipeline names its shaders by it.
	hash = hash_bytes(code, code_bytes);
	if (!dump_on && !umd_log_on())
		return hash;
	umd_logf("umd12 %s %s %s_%u_%u bytes %u hash %X container %u",
		 UMD_S(ddi), UMD_S(kind), UMD_S(stage_name(program_type)), (ULONG64)major, (ULONG64)minor,
		 (ULONG64)code_bytes, hash, (ULONG64)bytes);
	if (dump_on && container)
		dump_shader(hash, stage_name(program_type), major, minor, container, bytes);
	return hash;
}
