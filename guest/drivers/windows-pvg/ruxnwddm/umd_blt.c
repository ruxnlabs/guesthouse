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
#include "umd_blt_shaders.h"

// How often the destination is asked again, in presents: a window that
// changes size gets a new surface.
#define ASK_EVERY	32

typedef BOOL(WINAPI *SURFACE_IMPORT_NEXT)(ULONG64 token, UINT width, UINT height);

static HMODULE winemetal_module(void)
{
	HMODULE wm = GetModuleHandleW(
#ifdef _WIN64
		L"winemetal.dll"
#else
		L"winemetal32.dll"
#endif
	);
	return wm ? wm : GetModuleHandleW(L"winemetal.dll");
}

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
	ID3DDeviceContextState *state;
	ID3D11VertexShader *vs;
	ID3D11PixelShader *ps;
	ID3D11SamplerState *sampler;
	ID3D11Buffer *cb;
	BOOL broken;			// something could not be made: no more tries
	struct umd_blt_pair pairs[UMD_BLT_CACHE];
	struct umd_blt_pair *copy_pair;
	RECT last_src, last_dst;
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

// The copier's isolated context state, shaders, constant buffer and sampler, once.
static HRESULT make_copier(UMD_DEVICE *dev, struct umd_blt *b)
{
	static const D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
	D3D11_BUFFER_DESC bd;
	D3D11_SAMPLER_DESC sd;
	HRESULT hr;

	hr = ID3D11Device1_CreateDeviceContextState(dev->inner, 0, &level, 1, D3D11_SDK_VERSION,
						    &IID_ID3D11Device1, NULL, &b->state);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateVertexShader(dev->inner, g_blt_vs_dxbc, sizeof(g_blt_vs_dxbc), NULL, &b->vs);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreatePixelShader(dev->inner, g_blt_ps_dxbc, sizeof(g_blt_ps_dxbc), NULL, &b->ps);
	if (SUCCEEDED(hr)) {
		umd_zero(&bd, sizeof(bd));
		bd.ByteWidth = 16;
		bd.Usage = D3D11_USAGE_DYNAMIC;
		bd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
		bd.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
		hr = ID3D11Device1_CreateBuffer(dev->inner, &bd, NULL, &b->cb);
	}
	if (SUCCEEDED(hr)) {
		umd_zero(&sd, sizeof(sd));
		sd.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
		sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
		sd.MaxLOD = D3D11_FLOAT32_MAX;
		hr = ID3D11Device1_CreateSamplerState(dev->inner, &sd, &b->sampler);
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
		if (FAILED(make_copier(dev, b))) {
			umd_log("blt: the copier could not be made", 0);
			b->broken = TRUE;
		}
	}
	return b;
}

// A texture of the device over a surface, by its token.
static HRESULT surface_texture(ID3D11Device1 *device, ULONG64 token, UINT width, UINT height, UINT format, UINT bind,
			       ID3D11Texture2D **out)
{
	SURFACE_IMPORT_NEXT import_next =
		(SURFACE_IMPORT_NEXT)(void *)GetProcAddress(winemetal_module(), "RuxnSurfaceImportNext");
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
	return ID3D11Device1_CreateTexture2D(device, &d, NULL, out);
}

static HRESULT take_surfaces_direct(ID3D11Device1 *device, struct umd_blt *b, struct umd_blt_pair *p,
				    ULONG64 src_tok, UINT sw, UINT sh, UINT sf, ULONG64 dst_tok, UINT dw, UINT dh,
				    UINT df)
{
	HRESULT hr;

	drop_pair(b, p);
	hr = surface_texture(device, src_tok, sw, sh, sf, D3D11_BIND_SHADER_RESOURCE, &p->src);
	if (SUCCEEDED(hr))
		hr = surface_texture(device, dst_tok, dw, dh, df, D3D11_BIND_RENDER_TARGET, &p->dst);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateShaderResourceView(device, (ID3D11Resource *)p->src, NULL, &p->srv);
	if (SUCCEEDED(hr))
		hr = ID3D11Device1_CreateRenderTargetView(device, (ID3D11Resource *)p->dst, NULL, &p->rtv);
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

static struct umd_blt_pair *get_pair(ID3D11Device1 *device, struct umd_blt *b, ULONG64 src_tok, UINT sw, UINT sh,
				     UINT sf, ULONG64 dst_tok, UINT dw, UINT dh, UINT df)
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
	hr = take_surfaces_direct(device, b, slot, src_tok, sw, sh, sf, dst_tok, dw, dh, df);
	if (FAILED(hr)) {
		umd_log("blt: the surfaces could not be taken", (ULONG)hr);
		return NULL;
	}
	slot->last_used = ++b->use_clock;
	return slot;
}

// GPU draw on dev->context_inner with isolated state: executes after the frame's
// draws and before async present completion, with no CPU wait.
static void draw_rect(UMD_DEVICE *dev, struct umd_blt *b, struct umd_blt_pair *p, float u0, float v0, float u1,
		      float v1, float dx, float dy, float dw, float dh)
{
	D3D11_VIEWPORT vp = { dx, dy, dw, dh, 0, 1 };
	ID3DDeviceContextState *prev = NULL;
	ID3D11ShaderResourceView *null_srv = NULL;
	ID3D11RenderTargetView *null_rtv = NULL;
	D3D11_MAPPED_SUBRESOURCE m;

	ID3D11DeviceContext1_SwapDeviceContextState(dev->context_inner, b->state, &prev);
	if (SUCCEEDED(ID3D11DeviceContext1_Map(dev->context_inner, (ID3D11Resource *)b->cb, 0,
					       D3D11_MAP_WRITE_DISCARD, 0, &m))) {
		float rect[4] = { u0, v0, u1 - u0, v1 - v0 };

		umd_copy(m.pData, rect, sizeof(rect));
		ID3D11DeviceContext1_Unmap(dev->context_inner, (ID3D11Resource *)b->cb, 0);
	}
	ID3D11DeviceContext1_OMSetRenderTargets(dev->context_inner, 1, &p->rtv, NULL);
	ID3D11DeviceContext1_RSSetViewports(dev->context_inner, 1, &vp);
	ID3D11DeviceContext1_IASetPrimitiveTopology(dev->context_inner, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D11DeviceContext1_VSSetShader(dev->context_inner, b->vs, NULL, 0);
	ID3D11DeviceContext1_VSSetConstantBuffers(dev->context_inner, 0, 1, &b->cb);
	ID3D11DeviceContext1_PSSetShader(dev->context_inner, b->ps, NULL, 0);
	ID3D11DeviceContext1_PSSetShaderResources(dev->context_inner, 0, 1, &p->srv);
	ID3D11DeviceContext1_PSSetSamplers(dev->context_inner, 0, 1, &b->sampler);
	ID3D11DeviceContext1_Draw(dev->context_inner, 3, 0);
	ID3D11DeviceContext1_PSSetShaderResources(dev->context_inner, 0, 1, &null_srv);
	ID3D11DeviceContext1_OMSetRenderTargets(dev->context_inner, 1, &null_rtv, NULL);
	if (prev) {
		ID3D11DeviceContext1_SwapDeviceContextState(dev->context_inner, prev, NULL);
		ID3DDeviceContextState_Release(prev);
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
	if (!b->copy_pair || b->copy_pair->src_token != src_tok || ++b->presents % ASK_EVERY == 0) {
		static BOOL ask_logged;

		if (ask(dev, src->surface_token, &q)) {
			if (!ask_logged) {
				ask_logged = TRUE;
				umd_log("blt: destination token, and the result of taking it", q.dst_token);
				umd_log("blt: destination format, width, height",
					(ULONG64)q.format << 32 | q.width << 16 | q.height);
			}
			if (!b->copy_pair || q.dst_token != b->copy_pair->dst_token ||
			    src_tok != b->copy_pair->src_token || q.width != b->copy_pair->width ||
			    q.height != b->copy_pair->height) {
				b->copy_pair = get_pair(dev->inner, b, src_tok, src->width, src->height,
							concrete_format(src->format), q.dst_token, q.width, q.height,
							concrete_format(q.format));
			}
			b->last_src = (RECT){ q.src_left, q.src_top, q.src_right, q.src_bottom };
			b->last_dst = (RECT){ q.dst_left, q.dst_top, q.dst_right, q.dst_bottom };
		} else if (!ask_logged && ++b->presents > 2) {
			ask_logged = TRUE;
			umd_log("blt: ask returned 0 for src token", src->surface_token);
		}
	}
	if (b->copy_pair) {
		float u0 = 0.0f, v0 = 0.0f, u1 = 1.0f, v1 = 1.0f;
		float dx = 0.0f, dy = 0.0f, dw = (float)b->copy_pair->width, dh = (float)b->copy_pair->height;

		if (b->last_src.right > b->last_src.left && b->last_src.bottom > b->last_src.top &&
		    src->width && src->height) {
			u0 = (float)b->last_src.left / (float)src->width;
			v0 = (float)b->last_src.top / (float)src->height;
			u1 = (float)b->last_src.right / (float)src->width;
			v1 = (float)b->last_src.bottom / (float)src->height;
		}
		if (b->last_dst.right > b->last_dst.left && b->last_dst.bottom > b->last_dst.top) {
			LONG dl = b->last_dst.left < 0 ? 0 : b->last_dst.left;
			LONG dt = b->last_dst.top < 0 ? 0 : b->last_dst.top;
			LONG dr = b->last_dst.right > (LONG)b->copy_pair->width ? (LONG)b->copy_pair->width : b->last_dst.right;
			LONG db = b->last_dst.bottom > (LONG)b->copy_pair->height ? (LONG)b->copy_pair->height : b->last_dst.bottom;

			if (dr > dl && db > dt) {
				dx = (float)dl;
				dy = (float)dt;
				dw = (float)(dr - dl);
				dh = (float)(db - dt);
			}
		}
		b->copy_pair->last_used = ++b->use_clock;
		draw_rect(dev, b, b->copy_pair, u0, v0, u1, v1, dx, dy, dw, dh);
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
		p = get_pair(dev->inner, b, src->inner_token, src->width, src->height, primary_read_format(src->format),
			     src->surface_token, src->width, src->height, DXGI_FORMAT_B8G8R8A8_UNORM);
		if (p)
			draw_rect(dev, b, p, 0.0f, 0.0f, 1.0f, 1.0f, 0.0f, 0.0f, (float)src->width, (float)src->height);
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

		umd_lock(dev);
		b = ensure_copier(dev);
		if (b && !b->broken) {
			p = get_pair(dev->inner, b, src_tok, src->width, src->height, sf, dst_tok, dst->width,
				     dst->height, df);
			if (p)
				draw_rect(dev, b, p, (float)sr.left / src->width, (float)sr.top / src->height,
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
	release((IUnknown **)&b->state);
	umd_free(b);
	dev->blt = NULL;
}
