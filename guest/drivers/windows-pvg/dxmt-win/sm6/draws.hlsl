// SPDX-License-Identifier: MIT
// d3d12more's draw tests (d3d12more_draws.c).
//   vs_inst / ps_colour  a whole-target triangle coloured by a per-instance
//                        element: a draw of one instance at StartInstance 3
//                        reads element 3, and SV_InstanceID is still 0
//   vs_half / gs_cube    two instances, the left and the right half; a
//                        geometry shader that copies each triangle to the
//                        6 slices (folded into the vertex stage, N = 6)
//   ps_count             no render target: each pixel adds 1 to u0

static const float2 corners[3] = { float2(-1, -1), float2(-1, 3), float2(3, -1) };

struct Coloured {
	float4 pos : SV_Position;
	float4 colour : COLOR0;
};

Coloured vs_inst(uint id : SV_VertexID, uint inst : SV_InstanceID, float4 colour : COLOR0)
{
	Coloured o;
	// An instance number other than 0 moves the triangle off the target.
	o.pos = float4(corners[id] + float2(inst * 8.0, 0), 0, 1);
	o.colour = colour;
	return o;
}

float4 ps_colour(Coloured i) : SV_Target0
{
	return i.colour;
}

struct Half {
	float4 pos : SV_Position;
};

struct Layered {
	float4 pos : SV_Position;
	uint slice : SV_RenderTargetArrayIndex;
};

// Instance 0 the left half (x from -1 to 0), instance 1 the right half.
Half vs_half(uint id : SV_VertexID, uint inst : SV_InstanceID)
{
	static const float2 tri[6] = { float2(-1, -1), float2(-1, 1), float2(0, -1),
				       float2(0, -1), float2(-1, 1), float2(0, 1) };
	Half o;
	o.pos = float4(tri[id] + float2(inst, 0), 0, 1);
	return o;
}

[maxvertexcount(18)]
void gs_cube(triangle Half v[3], inout TriangleStream<Layered> stream)
{
	[unroll]
	for (uint face = 0; face < 6; face++) {
		[unroll]
		for (int i = 0; i < 3; i++) {
			Layered o;
			o.pos = v[i].pos;
			o.slice = face;
			stream.Append(o);
		}
		stream.RestartStrip();
	}
}

float4 ps_red(float4 pos : SV_Position) : SV_Target0
{
	return float4(1, 0, 0, 1);
}

RWByteAddressBuffer counter : register(u0);

void ps_count(float4 pos : SV_Position)
{
	counter.InterlockedAdd(0, 1);
}

// Geometry shaders no fold takes (they run in compute): a point becomes a
// quad over the bottom-right quarter; point p becomes p quads, one a row,
// each strip cut after its quad.
struct Point {
	float4 pos : SV_Position;
	uint id : POINTID;
};

struct Plain {
	float4 pos : SV_Position;
};

Point vs_point(uint id : SV_VertexID)
{
	Point o;
	o.pos = float4(0, 0, 0, 1);
	o.id = id;
	return o;
}

[maxvertexcount(4)]
void gs_sprite(point Point p[1], inout TriangleStream<Plain> stream)
{
	Plain v;
	v.pos = float4(0, -1, 0, 1); stream.Append(v);
	v.pos = float4(0, 0, 0, 1); stream.Append(v);
	v.pos = float4(1, -1, 0, 1); stream.Append(v);
	v.pos = float4(1, 0, 0, 1); stream.Append(v);
}

[maxvertexcount(12)]
void gs_rows(point Point p[1], inout TriangleStream<Plain> stream)
{
	uint n = p[0].id;
	float x0 = -1 + n * 0.5, x1 = x0 + 0.5;

	for (uint i = 0; i < n; i++) {
		float y0 = 1 - i * 0.5, y1 = y0 - 0.5;
		Plain v;

		v.pos = float4(x0, y1, 0, 1); stream.Append(v);
		v.pos = float4(x0, y0, 0, 1); stream.Append(v);
		v.pos = float4(x1, y1, 0, 1); stream.Append(v);
		v.pos = float4(x1, y0, 0, 1); stream.Append(v);
		stream.RestartStrip();
	}
}
