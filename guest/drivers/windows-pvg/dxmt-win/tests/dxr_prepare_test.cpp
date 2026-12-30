// SPDX-License-Identifier: MIT
// Run the same preparation functions on CPU before testing the Metal kernels.
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>

using uint = uint32_t;
using ulong = unsigned long;
using uchar = unsigned char;
using ushort = unsigned short;
#define constant const
#define device
#include "../helpers/ruxn_dxr.metal"
#undef device
#undef constant

int main()
{
	ulong output[2] = {}, raw = 88;
	ulong size[4] = {(ulong)output, 160, 0, (ulong)&raw};
	rt_size(size);
	assert(output[0] == 160 && raw == 88);
	raw = 2048;
	rt_size(size);
	assert(output[0] == raw);
	size[2] = 2;
	size[3] = 11;
	rt_size(size);
	assert(output[0] == 160 && output[1] == 11);

	static_assert(sizeof(ulong) == 8 && sizeof(RTParams) == 64 && sizeof(RTRepack) == 32);
	ulong child = 0x1234567887654321ul;
	alignas(8) uint src[32] = {}, dst[36] = {}, header[50] = {}, clone[50] = {};
	for (uint i = 0; i < 12; i++)
		src[i] = i + 1;
	src[12] = 0x7f123456;
	src[13] = 0x05876543;
	*(ulong *)(src + 14) = (ulong)&child;
	RTParams p{(ulong)header, (ulong)src, (ulong)dst, 5, 6, 4096, 2, 2, 0, 0};
	rt_prepare(p, 0);
	rt_prepare(p, 1);
	rt_prepare(p, 2);
	assert(header[0] == 5 && header[2] == 6 && header[4] == 4096 && header[6] == 2 && header[7] == 2);
	assert(header[16] == 0x876543 && !header[17]);
	const uint expected[] = {1, 5, 9, 2, 6, 10, 3, 7, 11, 4, 8, 12, 5, 127, 0x876543, 0x123456};
	assert(!memcmp(dst, expected, sizeof(expected)));
	assert(((ulong *)dst)[8] == child && ((ulong *)dst)[17] == ~0ul);
	ulong pointers[] = {0, (ulong)src};
	p.pointers = 1;
	p.src = (ulong)pointers;
	rt_prepare(p, 0);
	rt_prepare(p, 1);
	assert(((ulong *)dst)[8] == ~0ul && ((ulong *)dst)[17] == child);
	p.copy = 1;
	p.dst = (ulong)clone;
	p.src = (ulong)header;
	p.token = 7;
	rt_prepare(p, 0);
	rt_prepare(p, 1);
	assert(((ulong *)header)[4] == 72 && !memcmp(src, header + 34, 64));
	assert(!memcmp(clone + 18, header + 18, 128));
	assert(clone[0] == 7 && !clone[16] && clone[17] == 0x876543);
	uchar bytes[] = {1, 2, 3, 4, 5}, packed[6] = {};
	RTRepack repack{(ulong)bytes + 1, (ulong)packed, 2, 2, 2, 0};
	for (uint i = 0; i < 3; i++)
		rt_repack(repack, i);
	assert(!memcmp(packed, bytes + 1, 4) && !packed[4] && !packed[5]);
	static_assert(sizeof(RTCapture) == 80);
	ulong saved[28] = {};
	uint vertices[][4] = {{1, 2, 3, 0}, {4, 5, 6, 0}, {7, 8, 9, 0}};
	ushort ix[] = {1, 2, 0};
	RTCapture geometry{(ulong)saved, 64, 120, (ulong)vertices, (ulong)ix, (ulong)src,
		3, 16, 12, 12, 6, 2, 1, 3};
	for (uint i = 0; i < 4; ++i)
		rt_capture(geometry, i);
	assert(saved[8] == 1ul << 32 && saved[9] == 120 && saved[10] == 6ul << 32);
	assert(saved[11] == 3ul << 32 && !saved[12] && saved[13] == 168 && saved[14] == 12);
	assert(!memcmp(saved + 15, src, 48));
	for (uint i = 0; i < 3; ++i)
		assert(!memcmp((uint *)(saved + 21) + i * 3, vertices[ix[i]], 12));
	static_assert(sizeof(RTExport) == 88);
	ulong decoded[36] = {}, blob[36] = {};
	RTExport out{(ulong)decoded, (ulong)(saved + 8), {1, 2, 3, 4}, 152, 0, 18, 1, 1, 3, 0};
	for (uint i = 0; i != 20; ++i)
		rt_export(out, i);
	assert(decoded[0] == (1ul << 32 | 1) && decoded[2] == (ulong)(decoded + 8));
	assert(decoded[6] == (ulong)(decoded + 14) && !memcmp(decoded + 14, saved + 21, 36));
	out = {(ulong)blob, (ulong)(header + 18), {1, 2, 3, 4}, 216, 832, 16, 2, 2, 3, 1};
	for (uint i = 0; i != 16; ++i)
		rt_export(out, i);
	assert(blob[4] == 216 && blob[5] == 832 && blob[6] == 2 && !blob[7] && blob[8] == (ulong)&child);
	assert(blob[9] == (3ul << 32 | 2) && blob[10] == 2 && !memcmp(blob + 11, header + 18, 128));
	ulong replacement = 875;
	blob[8] = (ulong)&replacement;
	p.pointers = 0;
	p.copy = 2;
	p.src = (ulong)(blob + 11);
	rt_prepare(p, 0);
	rt_prepare(p, 1);
	assert(((ulong *)dst)[17] == replacement && ((ulong *)clone)[24] == (ulong)&replacement);
	assert(clone[17] == 0x876543);
	geometry = {(ulong)saved, 64, 120, (ulong)src, 0, 0, 2, 64, 24, 24, 0, 0, 0, 2};
	rt_capture(geometry, 0);
	rt_capture(geometry, 1);
	assert(saved[8] == 1 && saved[9] == 2 && saved[10] == 120 && saved[11] == 24);
	assert(!memcmp(saved + 15, src, 24) && !memcmp(saved + 18, src + 16, 24));
	out = {(ulong)decoded, (ulong)(saved + 8), {1, 2, 3, 4}, 112, 0, 13, 1, 1, 0, 0};
	for (uint i = 0; i != 13; ++i)
		rt_export(out, i);
	assert(decoded[3] == (ulong)(decoded + 8) && !memcmp(decoded + 8, src, 24));
	puts("DXR serialized TLAS relocation, decoded triangles and boxes passed");
	puts("DXR GPU header, instance transposition, pointer arrays, clone and vertex repack passed");
}
