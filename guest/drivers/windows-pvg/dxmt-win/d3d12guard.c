// SPDX-License-Identifier: MIT
//
// d3d12guard[-x64].exe system|warp counts|submit|wait
//
// The driver's two guards against GPU work without an end. All work here ends
// by itself within seconds, also when a guard fails.
//   counts   ExecuteIndirect with sizes the GPU copied. More than 65535 groups
//            in a dimension must run nothing, all others every group, also
//            more than 2^24 together. With a barrier after each, and then
//            without one between them.
//   submit   4 s of work with RUXN_GPU_LOSS_MS=1000. The program goes on
//            submitting, so one of its calls tells the runtime of the loss.
//   wait     the same, but the program only waits for its fence. The runtime
//            has to be told on a thread of its own.
// submit and wait expect a removed device, a fence at UINT64_MAX, a waiter that
// wakes and a queue that can be released. Exit code: 0 as expected, 1 no setup, 2 not as expected, 3 the
// waiter still slept after 15 s, 4 ended by the watchdog after 40 s.

#include "d3d12util.h"
#include <d3dcompiler.h>
#include <stdint.h>

enum { WORDS = 64, JOBS = 40, JOB_MS = 100, LISTS = 96, AFTER_LOSS = 8, ASLEEP_MS = 15000, WATCHDOG_MS = 40000 };

static const char shaders[] =
	"cbuffer C : register(b0) { uint slot, rounds; };\n"
	"RWByteAddressBuffer u : register(u0);\n"
	"[numthreads(1, 1, 1)] void add() { u.InterlockedAdd(slot * 4, 1); }\n"
	"[numthreads(64, 1, 1)] void work(uint3 id : SV_DispatchThreadID) {\n"
	"	uint x = id.x + slot;\n"
	"	for (uint i = 0; i < rounds; i++) x = (x ^ (x >> 13)) * 1664525 + 1013904223;\n"
	"	u.InterlockedXor(slot * 4, x);\n"
	"}\n";

static struct ctx c;
static ID3D12RootSignature *rs;
static ID3D12PipelineState *add, *work;
static ID3D12Resource *words, *readback;
static LARGE_INTEGER started, hz;

static double ms(void)
{
	LARGE_INTEGER now;

	QueryPerformanceCounter(&now);
	return (double)(now.QuadPart - started.QuadPart) * 1000 / (double)hz.QuadPart;
}

static DWORD WINAPI watchdog(void *unused)
{
	(void)unused;
	Sleep(WATCHDOG_MS);
	printf("STOP: still running after %u s, the watchdog ends the process\n", WATCHDOG_MS / 1000);
	TerminateProcess(GetCurrentProcess(), 4);
	return 0;
}

static int pipeline(const char *entry, ID3D12PipelineState **out)
{
	D3D12_COMPUTE_PIPELINE_STATE_DESC d = { .pRootSignature = rs };
	ID3DBlob *code = NULL, *error = NULL;
	HRESULT hr = D3DCompile(shaders, sizeof(shaders) - 1, NULL, NULL, NULL, entry, "cs_5_0", 0, 0, &code, &error);

	if (error)
		printf("%s\n", (char *)ID3D10Blob_GetBufferPointer(error));
	CHECK(entry, hr);
	d.CS.pShaderBytecode = ID3D10Blob_GetBufferPointer(code);
	d.CS.BytecodeLength = ID3D10Blob_GetBufferSize(code);
	CHECK(entry, ID3D12Device_CreateComputePipelineState(c.dev, &d, &IID_ID3D12PipelineState, (void **)out));
	return 0;
}

static int setup(const char *mode)
{
	D3D12_ROOT_PARAMETER p[2] = {
		{ .ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV },
		{ .ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, .Constants = { 0, 0, 2 } },
	};

	return util_open(mode, D3D_FEATURE_LEVEL_11_0, &c) || util_root_sig(&c, p, 2, &rs) ||
	       pipeline("add", &add) || pipeline("work", &work) ||
	       util_buffer(&c, &util_default_heap, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			   D3D12_RESOURCE_STATE_COMMON, &words) ||
	       util_buffer(&c, &util_readback_heap, WORDS * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			   &readback);
}

static void bind(ID3D12GraphicsCommandList *cl, ID3D12PipelineState *pso)
{
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetComputeRootUnorderedAccessView(cl, 0, ID3D12Resource_GetGPUVirtualAddress(words));
}

static void constants(ID3D12GraphicsCommandList *cl, UINT word, UINT rounds)
{
	const UINT v[2] = { word, rounds };

	ID3D12GraphicsCommandList_SetComputeRoot32BitConstants(cl, 1, 2, v, 0);
}

static void uav_barrier(ID3D12GraphicsCommandList *cl)
{
	D3D12_RESOURCE_BARRIER b = { .Type = D3D12_RESOURCE_BARRIER_TYPE_UAV };

	ID3D12GraphicsCommandList_ResourceBarrier(cl, 1, &b);
}

static int upload(const void *data, UINT bytes, ID3D12Resource **out)
{
	void *p;

	if (util_buffer(&c, &util_upload_heap, bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ, out))
		return 1;
	CHECK("Map", ID3D12Resource_Map(*out, 0, NULL, &p));
	memcpy(p, data, bytes);
	ID3D12Resource_Unmap(*out, 0, NULL);
	return 0;
}

static BOOL refused(const UINT g[3])
{
	return g[0] > 65535 || g[1] > 65535 || g[2] > 65535;
}

static int counts(void)
{
	static const UINT args[][3] = {
		{ 8, 1, 1 }, { 65536, 1, 1 }, { 4, 1, 1 }, { 4096, 4097, 1 }, { 65535, 1, 1 }, { 0, 5, 5 }, { 3, 5, 7 },
		{ 1, 65536, 1 }, { 1, 1, 65536 }, { 256, 3, 5 }, { 2, 1, 1 }, { 65537, 2, 1 },
	};
	enum { CASES = sizeof(args) / sizeof(args[0]), COUNTED = 2 * CASES };
	static const UINT limits[2] = { 2, 3 };
	const UINT bytes = sizeof(args) + sizeof(limits);
	BYTE data[sizeof(args) + sizeof(limits)];
	D3D12_INDIRECT_ARGUMENT_DESC a = { .Type = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH };
	D3D12_COMMAND_SIGNATURE_DESC sd = { 12, 1, &a, 0 };
	ID3D12CommandSignature *sig;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3D12Resource *up, *indirect;
	UINT *seen, bad = 0;

	memcpy(data, args, sizeof(args));
	memcpy(data + sizeof(args), limits, sizeof(limits));
	CHECK("signature", ID3D12Device_CreateCommandSignature(c.dev, &sd, NULL, &IID_ID3D12CommandSignature, (void **)&sig));
	if (upload(data, bytes, &up) ||
	    util_buffer(&c, &util_default_heap, bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, &indirect) ||
	    util_list(&c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, indirect, 0, up, 0, bytes);
	util_transition(cl, indirect, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
	bind(cl, add);
	for (UINT i = 0; i < 2 * CASES; i++) {	// first with a barrier after each, then without
		constants(cl, i, 0);
		ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 1, indirect, (i % CASES) * 12, NULL, 0);
		if (i < CASES)
			uav_barrier(cl);
	}
	for (UINT i = 0; i < 2; i++) {	// the first three with a count buffer
		constants(cl, COUNTED + i, 0);
		ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 3, indirect, 0, indirect, sizeof(args) + 4 * i);
	}
	util_transition(cl, words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, readback, 0, words, 0, WORDS * 4);
	if (util_run(&c, cl))
		return 2;
	CHECK("Map", ID3D12Resource_Map(readback, 0, NULL, (void **)&seen));
	for (UINT i = 0; i < 2 * CASES; i++) {
		const UINT *g = args[i % CASES];
		UINT want = refused(g) ? 0 : g[0] * g[1] * g[2];

		bad += seen[i] != want;
		printf("%s %s %u x %u x %u: %u groups ran, expected %u\n", seen[i] == want ? "ok  " : "FAIL",
		       i < CASES ? "barrier   " : "no barrier", g[0], g[1], g[2], seen[i], want);
	}
	for (UINT i = 0; i < 2; i++) {
		UINT want = i ? 12 : 8;

		bad += seen[COUNTED + i] != want;
		printf("%s count buffer %u: %u groups ran, expected %u\n", seen[COUNTED + i] == want ? "ok  " : "FAIL",
		       limits[i], seen[COUNTED + i], want);
	}
	// The driver logs what it refused when the allocator is reset.
	CHECK("Reset", ID3D12CommandAllocator_Reset(alloc));
	printf("%s: %u wrong. The driver's log names the refused sizes, once the large one, and the shader.\n", bad ? "FAIL" : "PASS", bad);
	return bad ? 2 : 0;
}

// Rounds of `work` that take about JOB_MS.
static int calibrate(UINT *rounds)
{
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;

	for (UINT n = 256, first = 1; ; n *= first ? 1 : 2, first = 0) {
		double start, took;

		if (util_list(&c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
			return 1;
		bind(cl, work);
		constants(cl, 0, n);
		ID3D12GraphicsCommandList_Dispatch(cl, 1024, 1, 1);
		start = ms();
		if (util_run(&c, cl))
			return 1;
		took = ms() - start;
		ID3D12GraphicsCommandList_Release(cl);
		ID3D12CommandAllocator_Release(alloc);
		if (first)	// it may have built the pipeline
			continue;
		if (took > JOB_MS * 5) {
			printf("a job of %u rounds took %.0f ms, too uneven to go on\n", n, took);
			return 1;
		}
		if (took >= JOB_MS * .4) {
			*rounds = (UINT)(n * (JOB_MS / took));
			printf("a job: %u rounds, about %u ms (%u took %.1f ms)\n", *rounds, JOB_MS, n, took);
			return 0;
		}
		if (n >= 1u << 22) {
			printf("no measurable job\n");
			return 1;
		}
	}
}

static int loss(BOOL submit)
{
	ID3D12CommandAllocator *alloc, *small;
	ID3D12GraphicsCommandList *cl, *lists[LISTS];
	ID3D12Resource *numbers;
	ID3D12Fence *fence;
	HANDLE woke = CreateEventW(NULL, FALSE, FALSE, NULL);
	UINT rounds, number[LISTS + 1], sent = 0, sent_at_loss = 0;
	volatile UINT *ran;
	double start, end = 0, lost = 0;
	DWORD r = WAIT_TIMEOUT;
	UINT64 value;
	HRESULT reason;

	if (calibrate(&rounds) || util_list(&c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	for (UINT i = 0; i <= LISTS; i++)
		number[i] = i;
	if (upload(number, sizeof(number), &numbers))
		return 1;
	CHECK("Map", ID3D12Resource_Map(readback, 0, NULL, (void **)&ran));
	ran[0] = 0;
	CHECK("allocator", ID3D12Device_CreateCommandAllocator(c.dev, D3D12_COMMAND_LIST_TYPE_DIRECT,
							       &IID_ID3D12CommandAllocator, (void **)&small));
	for (UINT i = 0; i < LISTS; i++) {	// each leaves its number, so the last one that ran is known
		CHECK("list", ID3D12Device_CreateCommandList(c.dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, small, NULL,
							     &IID_ID3D12GraphicsCommandList, (void **)&lists[i]));
		ID3D12GraphicsCommandList_CopyBufferRegion(lists[i], readback, 0, numbers, (i + 1) * 4, 4);
		CHECK("Close", ID3D12GraphicsCommandList_Close(lists[i]));
	}
	bind(cl, work);
	for (UINT i = 0; i < JOBS; i++) {
		constants(cl, i, rounds);
		ID3D12GraphicsCommandList_Dispatch(cl, 1024, 1, 1);
		uav_barrier(cl);
	}
	CHECK("Close", ID3D12GraphicsCommandList_Close(cl));
	CHECK("fence", ID3D12Device_CreateFence(c.dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&fence));
	CHECK("SetEventOnCompletion", ID3D12Fence_SetEventOnCompletion(fence, 1, woke));
	start = ms();
	ID3D12CommandQueue_ExecuteCommandLists(c.queue, 1, (ID3D12CommandList **)&cl);
	CHECK("Signal", ID3D12CommandQueue_Signal(c.queue, fence, 1));
	printf("%u jobs handed over, about %u ms\n", JOBS, JOBS * JOB_MS);
	if (submit) {
		while (sent < LISTS && (!lost || sent < sent_at_loss + AFTER_LOSS)) {
			if (!end && (r = WaitForSingleObject(woke, 50)) == WAIT_OBJECT_0)
				end = ms() - start;
			ID3D12CommandQueue_ExecuteCommandLists(c.queue, 1, (ID3D12CommandList **)&lists[sent++]);
			if (!lost && ID3D12Device_GetDeviceRemovedReason(c.dev) != S_OK) {
				lost = ms() - start;
				sent_at_loss = sent;
				printf("%.0f ms: the device is removed, at list %u\n", lost, sent);
			} else if (!lost && end) {
				break;	// all done, and no loss
			}
		}
	}
	// From here to the end of the wait no call into Direct3D.
	if (!end && (r = WaitForSingleObject(woke, ASLEEP_MS)) == WAIT_OBJECT_0)
		end = ms() - start;
	value = ID3D12Fence_GetCompletedValue(fence);
	reason = ID3D12Device_GetDeviceRemovedReason(c.dev);
	if (r == WAIT_OBJECT_0)
		printf("%.0f ms: the waiter woke\n", end);
	printf("fence %llu%s, removed reason 0x%08lx\n", (unsigned long long)value,
	       value == UINT64_MAX ? " (UINT64_MAX)" : "", (unsigned long)reason);
	// Leave the GPU free, and see which of the short lists still ran.
	double rest = start + 1.5 * JOBS * JOB_MS - ms();
	if (rest > 0)
		Sleep((DWORD)rest);
	if (submit)
		printf("short lists: %u sent, %u of them up to the loss, the last that ran was %u\n", sent, sent_at_loss, ran[0]);
	if (r != WAIT_OBJECT_0) {
		printf("FAIL: the waiter slept for %u s\n", ASLEEP_MS / 1000);
		return 3;
	}
	if (value == 1 && reason == S_OK) {
		if (end < 2000)
			printf("INCONCLUSIVE: the work ended after %.0f ms, before the guard had to act\n", end);
		else
			printf("FAIL: the driver let %.0f ms of work pass\n", end);
		return 2;
	}
	BOOL ok = value == UINT64_MAX && reason != S_OK && (!submit || (lost && ran[0] <= sent_at_loss));

	// A queue whose kernel context still waits must not hold up the program.
	printf("the queue and the device go\n");
	start = ms();
	ID3D12CommandQueue_Release(c.queue);
	printf("the queue is gone after %.0f ms\n", ms() - start);
	for (UINT i = 0; i < LISTS; i++)
		ID3D12GraphicsCommandList_Release(lists[i]);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12CommandAllocator_Release(small);
	ID3D12Resource_Release(numbers);
	ID3D12Resource_Release(readback);
	ID3D12Resource_Release(words);
	ID3D12PipelineState_Release(add);
	ID3D12PipelineState_Release(work);
	ID3D12RootSignature_Release(rs);
	ID3D12Fence_Release(fence);
	ID3D12Fence_Release(c.fence);
	if (c.info)
		ID3D12InfoQueue_Release(c.info);
	ULONG left = ID3D12Device_Release(c.dev);

	if (left)
		printf("the device stays, with %lu references, so its end was not tried\n", (unsigned long)left);
	else
		printf("the device is gone after %.0f ms\n", ms() - start);
	ok = ok && ms() - start < 3000;
	printf("%s\n", ok ? "PASS" : "FAIL");
	return ok ? 0 : 2;
}

int main(int argc, char **argv)
{
	const char *test = argc == 3 ? argv[2] : "";
	BOOL count = !strcmp(test, "counts"), submit = !strcmp(test, "submit");
	int r;

	if ((!count && !submit && strcmp(test, "wait")) || (strcmp(argv[1], "system") && strcmp(argv[1], "warp"))) {
		printf("usage: d3d12guard system|warp counts|submit|wait\n");
		return 1;
	}
	setvbuf(stdout, NULL, _IONBF, 0);
	QueryPerformanceFrequency(&hz);
	QueryPerformanceCounter(&started);
	// Read by the driver when it first waits. Without it the limit is 10 s,
	// longer than all of this test's work.
	if (!count)
		SetEnvironmentVariableA("RUXN_GPU_LOSS_MS", "1000");
	CloseHandle(CreateThread(NULL, 0, watchdog, NULL, 0, NULL));
	r = setup(argv[1]);
	if (!r)
		r = count ? counts() : loss(submit);
	printf("exit %d\n", r);
	// A removed device has nothing left to release in order.
	ExitProcess((UINT)r);
}
