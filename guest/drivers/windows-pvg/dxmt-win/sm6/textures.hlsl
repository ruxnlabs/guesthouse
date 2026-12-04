// SPDX-License-Identifier: MIT
// d3d12more's texture test (d3d12more_textures.c): one thread reads texel
// (0, 0) of t0 and stores it as four floats at the start of u0.

RWByteAddressBuffer result : register(u0);
SamplerState point_sampler : register(s0);

Texture2D<float4> plain : register(t0);
Texture2DArray<float4> slices : register(t0);
TextureCube<float4> cube : register(t0);

[numthreads(1, 1, 1)]
void cs_plain()
{
	result.Store4(0, asuint(plain.Load(int3(0, 0, 0))));
}

[numthreads(1, 1, 1)]
void cs_slices()
{
	result.Store4(0, asuint(slices.Load(int4(0, 0, 0, 0))));
}

// The +Y face (face 2) at its centre.
[numthreads(1, 1, 1)]
void cs_cube()
{
	result.Store4(0, asuint(cube.SampleLevel(point_sampler, float3(0, 1, 0), 0)));
}
