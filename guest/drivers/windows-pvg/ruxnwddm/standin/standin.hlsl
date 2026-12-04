// SPDX-License-Identifier: MIT
// The stand-in pipelines of RUXNUMD_PSO_STANDIN=1 (umd12_standin.c): shaders
// that use no resource, so they suit any root signature, and that draw and
// write nothing. The vertex shader's position has w = 0, which every clip
// test rejects; the pixel shader has no output; the compute shader is empty.

float4 vs_nothing() : SV_Position
{
	return float4(0, 0, 0, 0);
}

void ps_nothing()
{
}

[numthreads(1, 1, 1)]
void cs_nothing()
{
}
