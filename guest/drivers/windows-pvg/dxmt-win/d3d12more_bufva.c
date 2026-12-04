// SPDX-License-Identifier: MIT
//
// d3d12more's bufva test (see d3d12more.c for the program): the GPU
// addresses of buffers, as Direct3D 12 defines them and engines rely on.
//   - committed buffers of odd sizes (1, 100, 4096, 65537 bytes, 3 MiB + 5)
//     in default and upload heaps: each address a multiple of 64 KiB;
//   - heaps of 64 KiB and 4 MiB alignment, buffers placed at several
//     offsets: each address a multiple of 64 KiB, the one at offset 0 of
//     the 4 MiB-aligned heap a multiple of 4 MiB, and each address the
//     address at offset 0 plus its offset.
// Driver 0.3.141.0 handed out addresses only 32 KiB apart; an engine took a
// heap offset of 32768 from one, which the runtime refused (r141).

#include "d3d12more.h"

#define KIB 1024ull
#define MIB (1024ull * KIB)

static int check(const char *what, D3D12_GPU_VIRTUAL_ADDRESS va, UINT64 align)
{
	int bad = va % align != 0;

	printf("bufva %s: 0x%llx, %s of %llu\n", what, (unsigned long long)va, bad ? "NOT a multiple" : "a multiple",
	       (unsigned long long)align);
	return bad;
}

static int committed(struct ctx *c)
{
	static const UINT64 sizes[] = { 1, 100, 4096, 65537, 3 * MIB + 5 };
	const D3D12_HEAP_PROPERTIES *heaps[2] = { &util_default_heap, &util_upload_heap };
	UINT h, i, failed = 0;

	for (h = 0; h < 2; h++)
		for (i = 0; i < ARRAYSIZE(sizes); i++) {
			ID3D12Resource *b;
			char what[80];

			if (util_buffer(c, heaps[h], sizes[i], D3D12_RESOURCE_FLAG_NONE,
					h ? D3D12_RESOURCE_STATE_GENERIC_READ : D3D12_RESOURCE_STATE_COMMON, &b)) {
				printf("bufva committed %llu bytes: not made\n", (unsigned long long)sizes[i]);
				failed++;
				continue;
			}
			snprintf(what, sizeof(what), "committed %s buffer of %llu bytes", h ? "upload" : "default",
				 (unsigned long long)sizes[i]);
			failed += check(what, ID3D12Resource_GetGPUVirtualAddress(b), 64 * KIB);
			ID3D12Resource_Release(b);
		}
	return failed;
}

static int placed(struct ctx *c, UINT64 heap_align)
{
	static const UINT64 offsets[] = { 0, 64 * KIB, 192 * KIB, 4 * MIB, 5 * MIB + 64 * KIB };
	D3D12_HEAP_DESC hd = { 16 * MIB, util_default_heap, heap_align, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS };
	D3D12_GPU_VIRTUAL_ADDRESS base = 0;
	ID3D12Heap *heap;
	UINT i, failed = 0;
	HRESULT hr;

	hr = ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&heap);
	if (FAILED(hr)) {
		printf("bufva heap of %llu alignment: %08lx\n", (unsigned long long)heap_align, (unsigned long)hr);
		return 1;
	}
	for (i = 0; i < ARRAYSIZE(offsets); i++) {
		D3D12_RESOURCE_DESC rd;
		ID3D12Resource *b;
		D3D12_GPU_VIRTUAL_ADDRESS va;
		char what[96];

		util_buffer_desc(&rd, 100, D3D12_RESOURCE_FLAG_NONE);
		hr = ID3D12Device_CreatePlacedResource(c->dev, heap, offsets[i], &rd, D3D12_RESOURCE_STATE_COMMON, NULL,
						       &IID_ID3D12Resource, (void **)&b);
		if (FAILED(hr)) {
			printf("bufva placed at %llu in a heap of %llu alignment: %08lx\n", (unsigned long long)offsets[i],
			       (unsigned long long)heap_align, (unsigned long)hr);
			failed++;
			continue;
		}
		va = ID3D12Resource_GetGPUVirtualAddress(b);
		if (!offsets[i])
			base = va;
		snprintf(what, sizeof(what), "placed at %llu in a heap of %llu alignment", (unsigned long long)offsets[i],
			 (unsigned long long)heap_align);
		failed += check(what, va, offsets[i] ? 64 * KIB : heap_align);
		if (base && va != base + offsets[i]) {
			printf("bufva %s: not the address at offset 0 (0x%llx) plus the offset\n", what,
			       (unsigned long long)base);
			failed++;
		}
		ID3D12Resource_Release(b);
	}
	ID3D12Heap_Release(heap);
	return failed;
}

int test_buffer_addresses(struct ctx *c)
{
	int failed = committed(c);

	failed += placed(c, 64 * KIB);
	failed += placed(c, 4 * MIB);
	return failed != 0;
}
