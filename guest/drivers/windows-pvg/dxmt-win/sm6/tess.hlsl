// SPDX-License-Identifier: MIT
// d3d12more's tessellation tests (d3d12more_tess.c): flat quad patches,
// integer partitioning, so the tessellated patch covers exactly its
// rectangle whatever the factors. Patch p of a draw is x in [-1 + p, p],
// moved one to the right per instance; patch 0's factors are 3, patch 1's
// 5, and the edge they share is 4 on both sides (no cracks).

struct CP {
	float4 pos : POSITION;
};

struct PC {
	float edges[4] : SV_TessFactor;
	float inside[2] : SV_InsideTessFactor;
};

CP vs_cp(uint id : SV_VertexID, uint inst : SV_InstanceID)
{
	uint p = id / 4, c = id % 4;
	float2 corner = float2(c == 1 || c == 2 ? 1 : 0, c >= 2 ? 1 : 0);
	CP o;

	// float(p + inst): with uints, -1 + p would wrap to 4294967295 for
	// patch 0 of instance 0 and put it far off the target.
	o.pos = float4(-1.0 + float(p + inst) + corner.x, -1 + 2 * corner.y, 0, 1);
	return o;
}

PC hs_const(InputPatch<CP, 4> ip, uint pid : SV_PrimitiveID)
{
	float f = pid == 0 ? 3 : 5;
	PC o;

	o.edges[0] = pid == 1 ? 4 : f;	// u = 0, the left edge
	o.edges[1] = f;
	o.edges[2] = pid == 0 ? 4 : f;	// u = 1, the right edge
	o.edges[3] = f;
	o.inside[0] = f;
	o.inside[1] = f;
	return o;
}

[domain("quad")]
[partitioning("integer")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(4)]
[patchconstantfunc("hs_const")]
CP hs_main(InputPatch<CP, 4> ip, uint i : SV_OutputControlPointID)
{
	return ip[i];
}

[domain("quad")]
float4 ds_main(PC pc, float2 uv : SV_DomainLocation, const OutputPatch<CP, 4> p) : SV_Position
{
	float4 a = lerp(p[0].pos, p[1].pos, uv.x);
	float4 b = lerp(p[3].pos, p[2].pos, uv.x);

	return lerp(a, b, uv.y);
}
