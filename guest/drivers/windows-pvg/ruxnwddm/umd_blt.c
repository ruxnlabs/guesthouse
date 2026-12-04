// SPDX-License-Identifier: MIT
//
// Blt presents, copied on the device. A windowed swap chain of the older
// model presents by a kernel blt from its back buffer into the compositor's
// surface for the window, which the user-mode driver is not told (run rn43).
// The kernel driver notes where each blt went (blt_present.c); this file
// asks it, then before each present draws the program's back buffer into
// that surface with a second DXMT device of its own, so the program's
// state is untouched. A draw, not a copy: the two differ in format
// (Tutorial 7's back buffer is RGBA, the compositor's surface BGRA) and
// sampling turns one into the other. No CPU touches the pixels.
//
// The shaders are compiled from the HLSL below by Windows' own
// d3dcompiler_47.dll at the first such present.

#include "umd_inner.h"
#include <d3dcompiler.h>

// How often the destination is asked again, in presents: a window that
// changes size gets a new surface.
#define ASK_EVERY	32

typedef BOOL(WINAPI *SURFACE_IMPORT_NEXT)(ULONG64 token, UINT width, UINT height);
typedef HRESULT(WINAPI *D3D_COMPILE)(LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO *, ID3DInclude *, LPCSTR,
				     LPCSTR, UINT, UINT, ID3DBlob **, ID3DBlob **);

static const char shader_text[] =
	"cbuffer rect : register(b0) { float4 uv_rect; };\n"
	"Texture2D picture : register(t0);\n"
	"SamplerState sampled : register(s0);\n"
	"struct v { float4 at : SV_Position; float2 uv : TEXCOORD0; };\n"
	"v vs(uint id : SV_VertexID) {\n"
	"	float2 raw = float2((id << 1) & 2, id & 2);\n"
	"	v o;\n"
	"	o.uv = uv_rect.xy + raw * uv_rect.zw;\n"
	"	o.at = float4(raw * float2(2, -2) + float2(-1, 1), 0, 1);\n"
	"	return o;\n"
	"}\n"
	"float4 ps(v i) : SV_Target { return float4(picture.Sample(sampled, i.uv).rgb, 1); }\n";

#define UMD_BLT_CACHE	8

struct umd_blt_pair {
	ULONG64 src_token, dst_token;
	ID3D11Texture2D *src, *dst;
	ID3D11ShaderResourceView *srv;
	ID3D11RenderTargetView *rtv;
	UINT src_width, src_height, src_format;
	UINT width, height, dst_format;
	ULONG last_used;
};

struct umd_blt {
	ID3D11Device1 *device;
	ID3D11DeviceContext1 *context;
	ID3D11VertexShader *vs;
	ID3D11PixelShader *ps;
	ID3D11SamplerState *sampler;
	ID3D11Buffer *cb;
	BOOL broken;			// something could not be made: no more tries
	struct umd_blt_pair pairs[UMD_BLT_CACHE];
	struct umd_blt_pair *copy_pair;
	ULONG use_clock;
	ULONG presents;
};

static UINT concrete_format(UINT fmt)
{
	switch (fmt) {
	case DXGI_FORMAT_R8G8B8A8_TYPELESS:
		return DXGI_FORMAT_R8G8B8A8_UNORM;
	case DXGI_FORMAT_B8G8R8A8_TYPELESS:
		return DXGI_FORMAT_B8G8R8A8_UNORM;
	case DXGI_FORMAT_B8G8R8X8_TYPELESS:
		return DXGI_FORMAT_B8G8R8X8_UNORM;
	case DXGI_FORMAT_R10G10B10A2_TYPELESS:
		return DXGI_FORMAT_R10G10B10A2_UNORM;
	default:
		return fmt;
	}
}

static UINT primary_read_format(UINT fmt)
{
	switch (fmt) {
	case DXGI_FORMAT_R8G8B8A8_UNORM:
	case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB:
	case DXGI_FORMAT_R8G8B8A8_TYPELESS:
		return DXGI_FORMAT_R8G8B8A8_UNORM;
	case DXGI_FORMAT_R10G10B10A2_UNORM:
	case DXGI_FORMAT_R10G10B10A2_TYPELESS:
		return DXGI_FORMAT_R10G10B10A2_UNORM;
	default:
		return concrete_format(fmt);
	}
}

static ULONG64 inner_token_of(const UMD_RESOURCE *r)
{
	return r->inner_token ? r->inner_token : r->surface_token;
}

static void release(IUnknown **u)
{
	if (*u) {
		IUnknown_Release(*u);
		*u = NULL;
	}
}

static void drop_pair(struct umd_blt *b, struct umd_blt_pair *p)
{
	release((IUnknown **)&p->srv);
	release((IUnknown **)&p->rtv);
	release((IUnknown **)&p->src);
	release((IUnknown **)&p->dst);
	if (b->copy_pair == p)
		b->copy_pair = NULL;
	umd_zero(p, sizeof(*p));
}

static void drop_surfaces(struct umd_blt *b)
{
	UINT i;

	for (i = 0; i < UMD_BLT_CACHE; i++)
		drop_pair(b, &b->pairs[i]);
}

// The kernel driver's note of where this surface was last blt to.
static BOOL ask(UMD_DEVICE *dev, ULONG64 src_token, struct ruxnwddm_escape_blt_dest *q)
{
	D3DDDICB_ESCAPE esc;

	if (!dev->kt || !dev->kt->pfnEscapeCb)
		return FALSE;
	umd_zero(q, sizeof(*q));
	q->header.magic = RUXNWDDM_ESCAPE_MAGIC;
	q->header.version = RUXNWDDM_ESCAPE_VERSION;
	q->header.command = RUXNWDDM_ESCAPE_BLT_DEST;
	q->src_token = src_token;
	umd_zero(&esc, sizeof(esc));
	esc.pPrivateDriverData = q;
	esc.PrivateDriverDataSize = sizeof(*q);
	return SUCCEEDED(dev->kt->pfnEscapeCb(dev->adapter->runtime.handle, &esc)) && q->dst_token;
}

static HRESULT compile(D3D_COMPILE fn, const char *entry, const char *target, ID3DBlob **code)
{
	ID3DBlob *errors = NULL;
	HRESULT hr = fn(shader_text, sizeof(shader_text) - 1, "ruxn blt", NULL, NULL, entry, target, 0, 0, code,
			&errors);

	if (errors)
		ID3D10Blob_Release(errors);
	return hr;
}

// The copier's device, shaders, constant buffer and sampler, once.
static HRESULT make_copier(struct umd_blt *b)
{
	D3D11_BUFFER_DESC bd;
	D3D11_SAMPLER_DESC sd;
	ID3DBlob *code = NULL;
	D3D_COMPILE fn;
	HMODULE compiler;
	HRESULT hr;

	compiler = LoadLibraryW(L"d3dcompiler_47.dll");
	fn = compiler ? (D3D_COMPILE)(void *)GetProcAddress(compiler, "D3DCompile") : NULL;
	if (!fn)
		return E_FAIL;
	hr = umd_inner_make(&b->device, &b->context);
	if (SUCCEEDED(hr))
		hr = compile(fn, "vs", "vs_4_0", &code);
	if (SUCCEEDED(hr)) {
		hr = ID3D11Device1_CreateVertexShader(b->device, ID3D10Blob_GetBufferPointer(code),
						      ID3D10Blob_GetBufferSize(code), NULL, &b->vs);
		ID3D10Blob_Release(code);
		code = NULL;
	}
	if (SUCCEEDED(hr))
		hr = compile(fn, "ps", "ps_4_0", &code);
	if (SUCCEEDED(hr)) {
		hr = ID3D11Device1_CreatePixelShader(b->device, ID3D10Blob_GetBufferPointer(code),
						     ID3D10Blob_GetBufferSize(code), NULL, &b->ps);
		ID3D10Blob_Release(code);
	}
	if (SUCCEEDED(hr)) {
		umd_zero(&bd, sizeof(bd));
		bd.ByteWidth = 16;
		bd.Usage = D3D11_USAGE_DYNAMIC;
		bd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
		bd.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
		hr = ID3D11Device1_CreateBuffer(b->device, &bd, NULL, &b->cb);
	}
	if (SUCCEEDED(hr)) {
		umd_zero(&sd, sizeof(sd));
		sd.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
		sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
		sd.MaxLOD = D3D11_FLOAT32_MAX;
		hr = ID3D11Device1_CreateSamplerState(b->device, &sd, &b->sampler);
	}
	return hr;
}

static struct umd_blt *ensure_copier(UMD_DEVICE *dev)
{
	struct umd_blt *b = dev->blt;

	if (!b) {
		b = dev->blt = umd_alloc(sizeof(*b));
		if (!b)
			return NULL;
		umd_zero(b, sizeof(*b));
		if (FAILED(make_copier(b))) {
			umd_log("blt: the copier could not be made", 0);
			b->broken = TRUE;
		}
	}
	return b;
}

// A texture of the copier's device over a surface, by its token.
static HRESULT surface_texture(struct umd_blt *b, ULONG64 token, UINT width, UINT height, UINT format, UINT bind,
			       ID3D11Texture2D **out)
{
	SURFACE_IMPORT_NEXT import_next =
		(SURFACE_IMPORT_NEXT)(void *)GetProcAddress(GetModuleHandleW(L"winemetal.dll"), "RuxnSurfaceImportNext");
	D3D11_TEXTURE2D_DESC d;

	if (!import_next || !import_next(token, width, height))
		return E_FAIL;
	umd_zero(&d, sizeof(d));
	d.Width = width;
	d.Height = height;
	d.MipLevels = d.ArraySize = d.SampleDesc.Count = 1;
	d.Format = (DXGI_FORMAT)format;
	d.Usage = D3D11_USAGE_DEFAULT;
	d.BindFlags = bind;
	return ID3D11Device1_CreateTexture2D(b->device, &d, NULL, out);
}

static HRESULT take_surfaces_direct(struct umd_blt *b, struct umd_blt_pair *p, ULONG64 src_tok, UINT sw, UINT sh,
				    UINT sf, ULONG64 dst_tok, UINT dw, UINT dh, UINT df)
{
	HRESULT hr;

	drop_pair(b, p);
	hr = surface_texture(b, src_tok, sw, sh, sf, D3D11_BIND_SHADER_RESOURCE, &p->src);
	if (SUCCEEDED(hr))
		hr = surface_texture(b, dst_tok, dw, dh, df, D3D11_BIND_RENDER_TARGET, &p->dst);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateShaderResourceView(b->device, (ID3D11Resource *)p->src, NULL, &p->srv);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateRenderTargetView(b->device, (ID3D11Resource *)p->dst, NULL, &p->rtv);
	if (FAILED(hr)) {
		drop_pair(b, p);
		return hr;
	}
	p->src_token = src_tok;
	p->dst_token = dst_tok;
	p->src_width = sw;
	p->src_height = sh;
	p->src_format = sf;
	p->width = dw;
	p->height = dh;
	p->dst_format = df;
	return S_OK;
}

static struct umd_blt_pair *get_pair(struct umd_blt *b, ULONG64 src_tok, UINT sw, UINT sh, UINT sf,
				     ULONG64 dst_tok, UINT dw, UINT dh, UINT df)
{
	struct umd_blt_pair *slot = NULL;
	HRESULT hr;
	UINT i;

	for (i = 0; i < UMD_BLT_CACHE; i++) {
		struct umd_blt_pair *p = &b->pairs[i];

		if (p->src_token == src_tok && p->dst_token == dst_tok && p->src_width == sw && p->src_height == sh &&
		    p->src_format == sf && p->width == dw && p->height == dh && p->dst_format == df) {
			p->last_used = ++b->use_clock;
			return p;
		}
		if (!p->dst && !slot)
			slot = p;
	}
	if (!slot) {
		slot = &b->pairs[0];
		for (i = 1; i < UMD_BLT_CACHE; i++) {
			if (b->pairs[i].last_used < slot->last_used)
				slot = &b->pairs[i];
		}
	}
	hr = take_surfaces_direct(b, slot, src_tok, sw, sh, sf, dst_tok, dw, dh, df);
	if (FAILED(hr)) {
		umd_log("blt: the surfaces could not be taken", (ULONG)hr);
		return NULL;
	}
	slot->last_used = ++b->use_clock;
	return slot;
}

// The draw, waited for: what is written next is ready for the display or compositor.
static void draw_rect(struct umd_blt *b, struct umd_blt_pair *p, float u0, float v0, float u1, float v1, float dx,
		      float dy, float dw, float dh)
{
	D3D11_VIEWPORT vp = { dx, dy, dw, dh, 0, 1 };
	D3D11_QUERY_DESC qd = { D3D11_QUERY_EVENT, 0 };
	D3D11_MAPPED_SUBRESOURCE m;
	ID3D11Query *query;
	BOOL done = FALSE;

	if (SUCCEEDED(ID3D11DeviceContext1_Map(b->context, (ID3D11Resource *)b->cb, 0, D3D11_MAP_WRITE_DISCARD, 0,
					       &m))) {
		float rect[4] = { u0, v0, u1 - u0, v1 - v0 };

		umd_copy(m.pData, rect, sizeof(rect));
		ID3D11DeviceContext1_Unmap(b->context, (ID3D11Resource *)b->cb, 0);
	}
	ID3D11DeviceContext1_OMSetRenderTargets(b->context, 1, &p->rtv, NULL);
	ID3D11DeviceContext1_RSSetViewports(b->context, 1, &vp);
	ID3D11DeviceContext1_IASetPrimitiveTopology(b->context, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D11DeviceContext1_VSSetShader(b->context, b->vs, NULL, 0);
	ID3D11DeviceContext1_VSSetConstantBuffers(b->context, 0, 1, &b->cb);
	ID3D11DeviceContext1_PSSetShader(b->context, b->ps, NULL, 0);
	ID3D11DeviceContext1_PSSetShaderResources(b->context, 0, 1, &p->srv);
	ID3D11DeviceContext1_PSSetSamplers(b->context, 0, 1, &b->sampler);
	ID3D11DeviceContext1_Draw(b->context, 3, 0);
	if (SUCCEEDED(ID3D11Device1_CreateQuery(b->device, &qd, &query))) {
		ID3D11DeviceContext1_End(b->context, (ID3D11Asynchronous *)query);
		while (ID3D11DeviceContext1_GetData(b->context, (ID3D11Asynchronous *)query, &done, sizeof(done), 0) ==
		       S_FALSE)
			SwitchToThread();
		ID3D11Query_Release(query);
	}
}

// Before a blt present of src: its frame into the compositor's surface,
// once the kernel has named it. The caller has waited for the program's
// own work (umd_present.c).
void umd_blt_copy(UMD_DEVICE *dev, UMD_RESOURCE *src)
{
	struct ruxnwddm_escape_blt_dest q;
	struct umd_blt *b;
	ULONG64 src_tok;

	if (!dev->inner || !src || !src->surface_token)
		return;
	src_tok = inner_token_of(src);
	umd_lock(dev);
	b = ensure_copier(dev);
	if (!b || b->broken) {
		umd_unlock(dev);
		return;
	}
	if ((!b->copy_pair || b->copy_pair->src_token != src_tok || ++b->presents % ASK_EVERY == 0) &&
	    ask(dev, src->surface_token, &q) &&
	    (!b->copy_pair || q.dst_token != b->copy_pair->dst_token || src_tok != b->copy_pair->src_token)) {
		b->copy_pair = get_pair(b, src_tok, src->width, src->height, concrete_format(src->format), q.dst_token,
					q.width, q.height, concrete_format(q.format));
		umd_log("blt: destination token, and the result of taking it", q.dst_token);
		umd_log("blt: destination format, width, height", (ULONG64)q.format << 32 | q.width << 16 | q.height);
	}
	if (b->copy_pair) {
		b->copy_pair->last_used = ++b->use_clock;
		draw_rect(b, b->copy_pair, 0.0f, 0.0f, 1.0f, 1.0f, 0.0f, 0.0f, (float)b->copy_pair->width,
			  (float)b->copy_pair->height);
	}
	umd_unlock(dev);
}

// Before flipping a non-BGRA primary: GPU-only format conversion into its BGRA8 display surface.
void umd_blt_convert_primary(UMD_DEVICE *dev, UMD_RESOURCE *src)
{
	struct umd_blt *b;
	struct umd_blt_pair *p;

	if (!dev || !dev->inner || !src || !src->inner_token || !src->surface_token || !src->width || !src->height)
		return;
	umd_lock(dev);
	b = ensure_copier(dev);
	if (b && !b->broken) {
		p = get_pair(b, src->inner_token, src->width, src->height, primary_read_format(src->format),
			     src->surface_token, src->width, src->height, DXGI_FORMAT_B8G8R8A8_UNORM);
		if (p)
			draw_rect(b, p, 0.0f, 0.0f, 1.0f, 1.0f, 0.0f, 0.0f, (float)src->width, (float)src->height);
	}
	umd_unlock(dev);
}

void umd_blt_forget(UMD_DEVICE *dev, ULONG64 tok1, ULONG64 tok2)
{
	struct umd_blt *b;
	UINT i;

	if (!dev || (!tok1 && !tok2))
		return;
	umd_lock(dev);
	b = dev->blt;
	if (b) {
		for (i = 0; i < UMD_BLT_CACHE; i++) {
			struct umd_blt_pair *p = &b->pairs[i];

			if (!p->dst && !p->src)
				continue;
			if ((tok1 && (p->src_token == tok1 || p->dst_token == tok1)) ||
			    (tok2 && (p->src_token == tok2 || p->dst_token == tok2)))
				drop_pair(b, p);
		}
	}
	umd_unlock(dev);
}

// GPU-only DXGI Blt/Blt1 between two resources (format conversion and sub-rect scaling).
HRESULT umd_blt_resources(UMD_DEVICE *dev, UMD_RESOURCE *src, UINT src_sub, const RECT *src_rect,
			  UMD_RESOURCE *dst, UINT dst_sub, const RECT *dst_rect, BOOL resolve)
{
	static BOOL logged_skip;
	RECT sr, dr;
	LONG sw, sh, dw, dh;
	UINT sf, df;

	if (umd_inner_work_lost(dev))
		return D3DDDIERR_DEVICEREMOVED;
	if (!dev->inner || !src || !dst || !src->inner || !dst->inner || !src->width || !src->height ||
	    !dst->width || !dst->height)
		return S_OK;
	sr.left = 0;
	sr.top = 0;
	sr.right = (LONG)src->width;
	sr.bottom = (LONG)src->height;
	if (src_rect && src_rect->right > src_rect->left && src_rect->bottom > src_rect->top)
		sr = *src_rect;
	dr.left = 0;
	dr.top = 0;
	dr.right = (LONG)dst->width;
	dr.bottom = (LONG)dst->height;
	if (dst_rect && dst_rect->right > dst_rect->left && dst_rect->bottom > dst_rect->top)
		dr = *dst_rect;
	sw = sr.right - sr.left;
	sh = sr.bottom - sr.top;
	dw = dr.right - dr.left;
	dh = dr.bottom - dr.top;
	if (sw <= 0 || sh <= 0 || dw <= 0 || dh <= 0)
		return S_OK;
	if (!dev->blt_presents++) {
		umd_log("dxgi blt: src/dst format", (ULONG64)src->format << 32 | dst->format);
		umd_log("dxgi blt: src/dst tokens",
			(ULONG64)(src->surface_token != 0) << 32 | (dst->surface_token != 0));
	}
	sf = concrete_format(src->format);
	df = concrete_format(dst->format);
	if (!resolve && sf == df && sw == dw && sh == dh && src->samples <= 1 && dst->samples <= 1 &&
	    sr.left >= 0 && sr.top >= 0 && dr.left >= 0 && dr.top >= 0) {
		D3D11_BOX box = { (UINT)sr.left, (UINT)sr.top, 0, (UINT)sr.right, (UINT)sr.bottom, 1 };

		umd_lock(dev);
		ID3D11DeviceContext1_CopySubresourceRegion(dev->context_inner, dst->inner, dst_sub, (UINT)dr.left,
							   (UINT)dr.top, 0, src->inner, src_sub, &box);
		umd_unlock(dev);
		return S_OK;
	}
	if (resolve && src->samples > 1 && dst->samples <= 1 && sf == df) {
		umd_lock(dev);
		ID3D11DeviceContext1_ResolveSubresource(dev->context_inner, dst->inner, dst_sub, src->inner, src_sub,
							(DXGI_FORMAT)df);
		umd_unlock(dev);
		return S_OK;
	}
	if (inner_token_of(src) && inner_token_of(dst) && src_sub == 0 && dst_sub == 0) {
		ULONG64 src_tok = inner_token_of(src);
		ULONG64 dst_tok = inner_token_of(dst);
		struct umd_blt_pair *p;
		struct umd_blt *b;

		umd_inner_wait(dev);
		umd_lock(dev);
		b = ensure_copier(dev);
		if (b && !b->broken) {
			p = get_pair(b, src_tok, src->width, src->height, sf, dst_tok, dst->width, dst->height, df);
			if (p)
				draw_rect(b, p, (float)sr.left / src->width, (float)sr.top / src->height,
					  (float)sr.right / src->width, (float)sr.bottom / src->height, (float)dr.left,
					  (float)dr.top, (float)dw, (float)dh);
		}
		umd_unlock(dev);
		return S_OK;
	}
	if (!logged_skip) {
		logged_skip = TRUE;
		umd_log("dxgi blt: skipped (no surface)", (ULONG64)src->format << 32 | dst->format);
	}
	return S_OK;
}

void umd_blt_destroy(UMD_DEVICE *dev)
{
	struct umd_blt *b = dev->blt;

	if (!b)
		return;
	drop_surfaces(b);
	release((IUnknown **)&b->cb);
	release((IUnknown **)&b->sampler);
	release((IUnknown **)&b->vs);
	release((IUnknown **)&b->ps);
	if (b->context) {
		ID3D11DeviceContext1_ClearState(b->context);
		release((IUnknown **)&b->context);
	}
	release((IUnknown **)&b->device);
	umd_free(b);
	dev->blt = NULL;
}
