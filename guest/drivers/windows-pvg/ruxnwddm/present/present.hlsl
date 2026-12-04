// SPDX-License-Identifier: MIT
// The present's conversion (umd12_present_convert.c): a swap chain buffer of
// a format the display cannot show (R10G10B10A2, R8G8B8A8, R16G16B16A16
// float) drawn into the BGRA8 texture over the display surface. One
// triangle covers the target; each pixel loads the same pixel of the
// buffer, so no sampler and no scaling.

Texture2D<float4> buffer : register(t0);

float4 vs_cover(uint id : SV_VertexID) : SV_Position
{
	float2 at = float2((id << 1) & 2, id & 2);

	return float4(at * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps_load(float4 position : SV_Position) : SV_Target
{
	return buffer.Load(int3(position.xy, 0));
}
