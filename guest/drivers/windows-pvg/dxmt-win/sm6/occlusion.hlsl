// SPDX-License-Identifier: MIT
// A rectangle at one depth, for d3d12more's occlusion test: corners and
// depth from root constants (b0), drawn as a four-vertex triangle strip.

cbuffer Rect : register(b0)
{
	float x0, y0, x1, y1, z;
};

float4 vs_rect(uint id : SV_VertexID) : SV_Position
{
	return float4((id & 1) ? x1 : x0, (id & 2) ? y1 : y0, z, 1.0);
}

float4 ps_rect() : SV_Target0
{
	return float4(1.0, 1.0, 1.0, 1.0);
}
