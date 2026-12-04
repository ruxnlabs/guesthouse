// SPDX-License-Identifier: MIT
// The triangle of d3d12tri (make_dxbc.py's vs_4_0 and ps_4_0) in HLSL for
// shader model 6.0: corners and colours from the vertex's index, no vertex
// buffer.

struct VSOut {
	float4 pos : SV_Position;
	float4 col : COLOR0;
};

VSOut vs_main(uint id : SV_VertexID)
{
	static const float2 corners[3] = { float2(0.0, 0.5), float2(0.5, -0.5), float2(-0.5, -0.5) };
	static const float3 colours[3] = { float3(1, 0, 0), float3(0, 1, 0), float3(0, 0, 1) };
	VSOut o;

	o.pos = float4(corners[id], 0.0, 1.0);
	o.col = float4(colours[id], 1.0);
	return o;
}

float4 ps_main(VSOut i) : SV_Target0
{
	return i.col;
}
