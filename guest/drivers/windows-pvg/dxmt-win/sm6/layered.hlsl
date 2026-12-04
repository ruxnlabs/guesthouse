// SPDX-License-Identifier: MIT
// d3d12more's layered test in DXIL: a whole-target red triangle into slice 2.
//   vs_direct  writes SV_RenderTargetArrayIndex itself
//   vs_feed    hands the slice on in TEXCOORD1, and gs_route, a pass-through
//              geometry shader of the kind Unreal's WriteToSliceMainGS is,
//              sends it out as SV_RenderTargetArrayIndex (folded into the
//              vertex stage on the paravirtual device)

struct Direct {
	float4 pos : SV_Position;
	uint slice : SV_RenderTargetArrayIndex;
};

struct Feed {
	float4 pos : SV_Position;
	uint slice : TEXCOORD1;
};

struct Routed {
	float4 pos : SV_Position;
	uint slice : SV_RenderTargetArrayIndex;
};

static const float2 corners[3] = { float2(-1, -1), float2(-1, 3), float2(3, -1) };

Direct vs_direct(uint id : SV_VertexID)
{
	Direct o;
	o.pos = float4(corners[id], 0, 1);
	o.slice = 2;
	return o;
}

Feed vs_feed(uint id : SV_VertexID)
{
	Feed o;
	o.pos = float4(corners[id], 0, 1);
	o.slice = 2;
	return o;
}

[maxvertexcount(3)]
void gs_route(triangle Feed v[3], inout TriangleStream<Routed> stream)
{
	[unroll]
	for (int i = 0; i < 3; i++) {
		Routed o;
		o.pos = v[i].pos;
		o.slice = v[i].slice;
		stream.Append(o);
	}
}

float4 ps_red(float4 pos : SV_Position) : SV_Target0
{
	return float4(1, 0, 0, 1);
}
