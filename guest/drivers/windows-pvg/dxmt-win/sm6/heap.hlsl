// SPDX-License-Identifier: MIT
// Shader model 6.6: the same as cs_index through a directly indexed
// descriptor heap (descriptor 0 of the bound CBV/SRV/UAV heap); built with
// the root signature flag CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED.
[numthreads(64, 1, 1)]
void cs_heap(uint3 id : SV_DispatchThreadID)
{
	RWByteAddressBuffer heap_u0 = ResourceDescriptorHeap[0];
	heap_u0.Store(id.x * 4, id.x);
}
