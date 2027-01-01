// SPDX-License-Identifier: MIT
// Native Mac unit test for wm_shader.c's two-tier reflection cache, lazy
// SM50Initialize materialization, invalid-DXBC error preservation, and .rxrf/.rxac
// corruption handling. Compiles wm_shader.c with a minimal POSIX shim for Win32
// file/sync primitives and mocked airconv_SM50* entry points.

#include <assert.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

// Minimal Win32 shim so wm_shader.c compiles natively on macOS under ASAN/TSAN.
#define _WIN64 1
#define RUXN_NO_STANDIN 1
#define WINAPI
#define CALLBACK
#define __declspec(x)
#define MAX_PATH 512
#define INVALID_HANDLE_VALUE ((HANDLE)(intptr_t)-1)
#define GENERIC_READ 1u
#define GENERIC_WRITE 2u
#define FILE_SHARE_READ 1u
#define FILE_SHARE_WRITE 2u
#define FILE_SHARE_DELETE 4u
#define OPEN_EXISTING 3u
#define CREATE_ALWAYS 2u
#define FILE_ATTRIBUTE_NORMAL 0u
#define MOVEFILE_REPLACE_EXISTING 1u
#define ERROR_ALREADY_EXISTS EEXIST

typedef int BOOL;
typedef int32_t LONG;
typedef uint32_t DWORD;
typedef int64_t LONGLONG;
typedef void *HANDLE, *PVOID;
typedef union { int64_t QuadPart; } LARGE_INTEGER;
typedef struct { pthread_once_t once; } INIT_ONCE, *PINIT_ONCE;
#define INIT_ONCE_STATIC_INIT { PTHREAD_ONCE_INIT }
typedef BOOL (*PINIT_ONCE_FN)(PINIT_ONCE, PVOID, PVOID *);
typedef pthread_rwlock_t SRWLOCK;
#define SRWLOCK_INIT PTHREAD_RWLOCK_INITIALIZER
#define TRUE 1
#define FALSE 0

static PINIT_ONCE_FN g_init_fn;
static PINIT_ONCE g_init_once;
static void run_init_once(void) { g_init_fn(g_init_once, NULL, NULL); }
static BOOL InitOnceExecuteOnce(PINIT_ONCE once, PINIT_ONCE_FN fn, PVOID param, PVOID *ctx)
{
	(void)param;
	(void)ctx;
	g_init_fn = fn;
	g_init_once = once;
	pthread_once(&once->once, run_init_once);
	return TRUE;
}

static void InitializeSRWLock(SRWLOCK *l) { pthread_rwlock_init(l, NULL); }
static void AcquireSRWLockExclusive(SRWLOCK *l) { pthread_rwlock_wrlock(l); }
static void ReleaseSRWLockExclusive(SRWLOCK *l) { pthread_rwlock_unlock(l); }
static void AcquireSRWLockShared(SRWLOCK *l) { pthread_rwlock_rdlock(l); }
static void ReleaseSRWLockShared(SRWLOCK *l) { pthread_rwlock_unlock(l); }

static LONG InterlockedIncrement(volatile LONG *p) { return __atomic_add_fetch(p, 1, __ATOMIC_SEQ_CST); }
static DWORD GetCurrentProcessId(void) { return (DWORD)getpid(); }
static DWORD GetCurrentThreadId(void) { return (DWORD)(uintptr_t)pthread_self(); }
static DWORD GetLastError(void) { return (DWORD)errno; }
static char *_strdup(const char *s) { return strdup(s); }

static void normalize_path(const char *in, char *out, size_t cap)
{
	size_t i = 0;

	for (; in[i] && i + 1 < cap; i++)
		out[i] = in[i] == '\\' ? '/' : in[i];
	out[i] = 0;
}

static DWORD GetEnvironmentVariableA(const char *name, char *out, DWORD size)
{
	const char *v = getenv(name);

	if (!v || strlen(v) >= size)
		return 0;
	strcpy(out, v);
	return (DWORD)strlen(v);
}

static BOOL CreateDirectoryA(const char *path, void *sa)
{
	char p[MAX_PATH];

	(void)sa;
	normalize_path(path, p, sizeof(p));
	return mkdir(p, 0755) == 0;
}

static HANDLE CreateFileA(const char *path, DWORD access, DWORD share, void *sa,
			  DWORD disp, DWORD flags, HANDLE tmpl)
{
	char p[MAX_PATH];
	int oflags = 0;
	int fd;

	(void)share;
	(void)sa;
	(void)flags;
	(void)tmpl;
	normalize_path(path, p, sizeof(p));
	if (access & GENERIC_WRITE)
		oflags = O_WRONLY | (disp == CREATE_ALWAYS ? (O_CREAT | O_TRUNC) : 0);
	else
		oflags = O_RDONLY;
	fd = open(p, oflags, 0644);
	return fd < 0 ? INVALID_HANDLE_VALUE : (HANDLE)(intptr_t)(fd + 1);
}

static BOOL CloseHandle(HANDLE h)
{
	if (h == INVALID_HANDLE_VALUE)
		return FALSE;
	return close((int)(intptr_t)h - 1) == 0;
}

static BOOL GetFileSizeEx(HANDLE h, LARGE_INTEGER *out)
{
	struct stat st;

	if (fstat((int)(intptr_t)h - 1, &st) != 0)
		return FALSE;
	out->QuadPart = st.st_size;
	return TRUE;
}

static BOOL ReadFile(HANDLE h, void *buf, DWORD len, DWORD *got, void *ov)
{
	ssize_t n;

	(void)ov;
	n = read((int)(intptr_t)h - 1, buf, len);
	if (n < 0)
		return FALSE;
	*got = (DWORD)n;
	return TRUE;
}

static BOOL WriteFile(HANDLE h, const void *buf, DWORD len, DWORD *wrote, void *ov)
{
	ssize_t n;

	(void)ov;
	n = write((int)(intptr_t)h - 1, buf, len);
	if (n < 0)
		return FALSE;
	*wrote = (DWORD)n;
	return TRUE;
}

static BOOL MoveFileExA(const char *src, const char *dst, DWORD flags)
{
	char s[MAX_PATH], d[MAX_PATH];

	(void)flags;
	normalize_path(src, s, sizeof(s));
	normalize_path(dst, d, sizeof(d));
	return rename(s, d) == 0;
}

static BOOL DeleteFileA(const char *path)
{
	char p[MAX_PATH];

	normalize_path(path, p, sizeof(p));
	return unlink(p) == 0;
}

// Stub headers prevented via macro guards.
#define _WINDOWS_
#define WINEMETAL_PVG_H
#define WM_AIR_COMPILER_ID "test-compiler-v1"

void pvg_log(const char *fmt, ...) { (void)fmt; }
bool wm_tracing(void) { return false; }
void wm_aircache_note_store(const char *dir) { (void)dir; }
void wm_aircache_touch_if_old(const char *path) { (void)path; }
void wm_aircache_touch_handle_if_old(HANDLE f, const char *path) { (void)f; (void)path; }

struct pvg_dxr_facts;
bool pvg_dxr_library_exports(const void *b, uint32_t s, void *c, bool (*v)(void *, const char *))
{ (void)b; (void)s; (void)c; (void)v; return false; }
bool pvg_dxr_library_facts(const void *b, uint32_t s, void *c, bool (*v)(void *, const struct pvg_dxr_facts *))
{ (void)b; (void)s; (void)c; (void)v; return false; }

// Pull in wm_shader.c directly so we can inspect/reset statics and verify every path.
#include "../wm_shader.c"

// Mocked airconv implementation with atomic counters.
static volatile LONG mock_init_calls;
static volatile LONG mock_compile_calls;
static volatile LONG mock_args_calls;
static volatile LONG mock_destroy_calls;

struct mock_shader {
	uint32_t tag;
	bool clamped; // mirrors airconv's hull-shader payload clamping inside `if (pRefl)`
};
struct mock_bitcode {
	char data[64];
	size_t size;
};

int airconv_SM50Initialize(const void *code, size_t size, sm50_shader_t *out,
			   struct MTL_SHADER_REFLECTION *refl, sm50_error_t *err)
{
	InterlockedIncrement(&mock_init_calls);
	if (err)
		*err = NULL;
	if (!code || size < 4 || memcmp(code, "DXBC", 4) != 0) {
		if (err)
			*err = strdup("Invalid DXBC bytecode");
		return 1;
	}
	struct mock_shader *s = calloc(1, sizeof(*s));
	s->tag = 0x51525354u ^ (uint32_t)size;
	if (refl) {
		memset(refl, 0, sizeof(*refl));
		refl->ConstanttBufferTableBindIndex = 3;
		refl->ArgumentBufferBindIndex = 5;
		refl->NumConstantBuffers = 2;
		refl->NumArguments = 4;
		refl->NumOutputElement = (uint32_t)(size & 0xffu);
		refl->PixelShader.ValidRenderTargets = 0x3;
		s->clamped = true;
	}
	*out = s;
	return 0;
}

void airconv_SM50Destroy(sm50_shader_t s)
{
	if (s) {
		InterlockedIncrement(&mock_destroy_calls);
		free(s);
	}
}

int airconv_SM50Compile(sm50_shader_t s, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *args,
			const char *fn, sm50_bitcode_t *out, sm50_error_t *err)
{
	struct mock_shader *ms = (struct mock_shader *)s;
	struct mock_bitcode *bc = calloc(1, sizeof(*bc));

	(void)args;
	(void)err;
	assert(ms != NULL && (ms->tag & 0xffff0000u) == 0x51520000u);
	assert(ms->clamped); // ensure_inner must pass non-NULL pRefl so hull clamping runs
	InterlockedIncrement(&mock_compile_calls);
	bc->size = (size_t)snprintf(bc->data, sizeof(bc->data), "MTLB:%s:%u", fn ? fn : "", ms->tag);
	*out = bc;
	return 0;
}

void airconv_SM50GetCompiledBitcode(sm50_bitcode_t bc, struct SM50_COMPILED_BITCODE *out)
{
	struct mock_bitcode *mb = (struct mock_bitcode *)bc;
	out->Data = mb->data;
	out->Size = mb->size;
}

void airconv_SM50DestroyBitcode(sm50_bitcode_t bc) { free(bc); }
size_t airconv_SM50GetErrorMessage(sm50_error_t e, char *buf, size_t n)
{
	const char *s = (const char *)e;
	size_t l = s ? strlen(s) : 0;
	if (l > n) l = n;
	if (l) memcpy(buf, s, l);
	return l;
}
void airconv_SM50FreeError(sm50_error_t e) { free(e); }

void airconv_SM50GetArgumentsInfo(sm50_shader_t s, struct MTL_SM50_SHADER_ARGUMENT *cb,
				  struct MTL_SM50_SHADER_ARGUMENT *args)
{
	struct mock_shader *ms = (struct mock_shader *)s;
	assert(ms != NULL);
	InterlockedIncrement(&mock_args_calls);
	if (cb) cb[0].SM50BindingSlot = 7;
	if (args) args[0].SM50BindingSlot = 9;
}

// Unused stage mocks required at link time.
int airconv_SM50InitializeFoldedVertex(const void *a, size_t b, const void *c, size_t d,
				       sm50_shader_t *e, struct MTL_SHADER_REFLECTION *f, sm50_error_t *g)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; return 1; }
int airconv_SM50InitializeFoldedVertexEx(const void *a, size_t b, const void *c, size_t d,
					 sm50_shader_t *e, struct MTL_SHADER_REFLECTION *f, sm50_error_t *g, uint32_t *h)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; (void)h; return 1; }
int airconv_SM50CompileTessellationPipelineHull(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileTessellationPipelineDomain(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileGeometryPipelineVertex(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileGeometryPipelineGeometry(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileGeometryPipelineComputeVertex(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileGeometryPipelineComputeGeometry(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileGeometryPipelineDrawVertex(sm50_shader_t a, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *b, const char *c, sm50_bitcode_t *d, sm50_error_t *e)
{ (void)a; (void)b; (void)c; (void)d; (void)e; return 1; }
int airconv_SM50GetGeometryComputeLayout(sm50_shader_t a, sm50_shader_t b, struct SM50_GEOMETRY_COMPUTE_LAYOUT *c)
{ (void)a; (void)b; (void)c; return 1; }
int airconv_SM50CompileTessellationPipelineHullKernel(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50CompileTessellationPipelineDomainPostTessellation(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return 1; }
int airconv_SM50GetTessellationKernelLayout(sm50_shader_t a, struct SM50_TESSELLATION_KERNEL_LAYOUT *b)
{ (void)a; (void)b; return 1; }
int airconv_SM50CompileConservativeRasterObject(sm50_shader_t a, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *b, const char *c, sm50_bitcode_t *d, sm50_error_t *e)
{ (void)a; (void)b; (void)c; (void)d; (void)e; return 1; }
int airconv_SM50CompileConservativeRasterMesh(sm50_shader_t a, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *b, const char *c, sm50_bitcode_t *d, sm50_error_t *e)
{ (void)a; (void)b; (void)c; (void)d; (void)e; return 1; }
int airconv_SM50CompileConservativeRasterFragment(sm50_shader_t a, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *b, const char *c, sm50_bitcode_t *d, sm50_error_t *e)
{ (void)a; (void)b; (void)c; (void)d; (void)e; return 1; }
int airconv_SM50CompileFoldedVertexDXBC(sm50_shader_t a, sm50_shader_t b, struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *c, const char *d, sm50_bitcode_t *e, sm50_error_t *f, uint32_t *g)
{ (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; return 1; }

struct race_ctx {
	sm50_shader_t shader;
	int id;
};

static void *race_compile_miss(void *arg)
{
	struct race_ctx *rc = arg;
	struct SM50_SHADER_COMMON_DATA common = {
		.type = SM50_SHADER_COMMON,
		.next = NULL,
		.metal_version = SM50_SHADER_METAL_310,
		.flags = (uint32_t)(rc->id + 1),
	};
	sm50_bitcode_t bc = NULL;
	sm50_error_t err = NULL;
	char fn[32];

	snprintf(fn, sizeof(fn), "miss_fn_%d", rc->id);
	assert(SM50Compile(rc->shader, (struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *)&common, fn, &bc, &err) == 0);
	assert(bc != NULL);
	SM50DestroyBitcode(bc);
	return NULL;
}

int main(void)
{
	char tmpdir[256];
	snprintf(tmpdir, sizeof(tmpdir), "/tmp/wm_shader_cache_test_%d", (int)getpid());
	mkdir(tmpdir, 0755);
	setenv("RUXN_AIR_CACHE_DIR", tmpdir, 1);
	unsetenv("RUXN_AIR_CACHE");

	const char good_dxbc[] = "DXBC_synthetic_valid_shader_payload_1234567890";
	const char bad_dxbc[] = "NOPE_invalid_bytecode";
	struct SM50_SHADER_COMMON_DATA common = {
		.type = SM50_SHADER_COMMON,
		.next = NULL,
		.metal_version = SM50_SHADER_METAL_310,
		.flags = 0,
	};
	struct MTL_SHADER_REFLECTION r1 = {0}, r2 = {0}, r3 = {0};
	sm50_shader_t s = NULL;
	sm50_bitcode_t bc = NULL;
	sm50_error_t err = NULL;
	struct SM50_COMPILED_BITCODE out = {0};

	// 1. Invalid DXBC fails synchronously and is never cached.
	assert(SM50Initialize(bad_dxbc, sizeof(bad_dxbc), &s, &r1, &err) != 0);
	assert(err != NULL && mock_init_calls == 1);
	SM50FreeError(err);
	err = NULL;
	assert(SM50Initialize(bad_dxbc, sizeof(bad_dxbc), &s, &r1, &err) != 0);
	assert(mock_init_calls == 2);
	SM50FreeError(err);

	// 2. Cold valid DXBC initializes synchronously and populates both .rxrf and .rxac.
	assert(SM50Initialize(good_dxbc, sizeof(good_dxbc), &s, &r1, &err) == 0);
	assert(mock_init_calls == 3);
	assert(SM50Compile(s, (struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *)&common, "main_ps", &bc, &err) == 0);
	assert(mock_compile_calls == 1);
	SM50GetCompiledBitcode(bc, &out);
	assert(out.Size > 0 && memcmp(out.Data, "MTLB:main_ps:", 13) == 0);
	SM50DestroyBitcode(bc);
	SM50Destroy(s);

	// 3. Warm in-memory hit + .rxac hit: ZERO airconv_SM50Initialize and ZERO airconv_SM50Compile calls!
	assert(SM50Initialize(good_dxbc, sizeof(good_dxbc), &s, &r2, &err) == 0);
	assert(memcmp(&r1, &r2, sizeof(r1)) == 0);
	assert(mock_init_calls == 3);
	assert(SM50Compile(s, (struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *)&common, "main_ps", &bc, &err) == 0);
	assert(mock_init_calls == 3 && mock_compile_calls == 1);
	SM50GetCompiledBitcode(bc, &out);
	assert(out.Size > 0 && memcmp(out.Data, "MTLB:main_ps:", 13) == 0);
	SM50DestroyBitcode(bc);
	SM50Destroy(s);

	// 4. Simulate new process by clearing in-memory reflection table: disk .rxrf + .rxac HIT!
	memset(refl_mem_slots, 0, sizeof(refl_mem_slots));
	assert(SM50Initialize(good_dxbc, sizeof(good_dxbc), &s, &r3, &err) == 0);
	assert(memcmp(&r1, &r3, sizeof(r1)) == 0);
	assert(mock_init_calls == 3);
	assert(SM50Compile(s, (struct SM50_SHADER_COMPILATION_ARGUMENT_DATA *)&common, "main_ps", &bc, &err) == 0);
	assert(mock_init_calls == 3 && mock_compile_calls == 1);
	SM50DestroyBitcode(bc);

	// 5. Concurrent .rxac cache MISSes on the same lazy shader materialize inner ONCE.
	pthread_t th[8];
	struct race_ctx ctx[8];
	for (int i = 0; i < 8; i++) {
		ctx[i].shader = s;
		ctx[i].id = i;
		pthread_create(&th[i], NULL, race_compile_miss, &ctx[i]);
	}
	for (int i = 0; i < 8; i++)
		pthread_join(th[i], NULL);
	assert(mock_init_calls == 4);
	assert(mock_compile_calls == 9);
	SM50Destroy(s);

	// 6. SM50GetArgumentsInfo materializes a lazy shader on demand.
	assert(SM50Initialize(good_dxbc, sizeof(good_dxbc), &s, &r2, &err) == 0);
	assert(mock_init_calls == 4);
	struct MTL_SM50_SHADER_ARGUMENT cb[1] = {0}, args[1] = {0};
	SM50GetArgumentsInfo(s, cb, args);
	assert(mock_init_calls == 5 && mock_args_calls == 1);
	assert(cb[0].SM50BindingSlot == 7 && args[0].SM50BindingSlot == 9);
	SM50Destroy(s);

	// 7. Corrupt .rxrf on disk is rejected and falls back cleanly to synchronous airconv_SM50Initialize.
	memset(refl_mem_slots, 0, sizeof(refl_mem_slots));
	DIR *d = opendir(tmpdir);
	assert(d != NULL);
	struct dirent *ent;
	int corrupted = 0;
	while ((ent = readdir(d)) != NULL) {
		size_t nl = strlen(ent->d_name);
		if (nl > 5 && strcmp(ent->d_name + nl - 5, ".rxrf") == 0) {
			char p[512];
			snprintf(p, sizeof(p), "%s/%s", tmpdir, ent->d_name);
			int fd = open(p, O_RDWR);
			assert(fd >= 0);
			uint8_t byte = 0;
			assert(pread(fd, &byte, 1, sizeof(struct wm_refl_hdr)) == 1);
			byte ^= 0xff;
			assert(pwrite(fd, &byte, 1, sizeof(struct wm_refl_hdr)) == 1);
			close(fd);
			corrupted++;
		}
	}
	closedir(d);
	assert(corrupted == 1);
	assert(SM50Initialize(good_dxbc, sizeof(good_dxbc), &s, &r2, &err) == 0);
	assert(mock_init_calls == 6 && memcmp(&r1, &r2, sizeof(r1)) == 0);
	SM50Destroy(s);

	// Clean up temp directory.
	d = opendir(tmpdir);
	if (d) {
		while ((ent = readdir(d)) != NULL) {
			if (ent->d_name[0] == '.') continue;
			char p[512];
			snprintf(p, sizeof(p), "%s/%s", tmpdir, ent->d_name);
			unlink(p);
		}
		closedir(d);
	}
	rmdir(tmpdir);
	printf("shader_cache_test: PASS (inits=%d compiles=%d refl_hits=%d cache_hits=%d)\n",
	       (int)mock_init_calls, (int)mock_compile_calls, (int)refl_hits, (int)cache_hits);
	return 0;
}
