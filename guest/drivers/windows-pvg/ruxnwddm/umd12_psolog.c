// SPDX-License-Identifier: MIT
//
// A pipeline state the inner device refused, written to the RUXNUMD_LOG log
// with everything needed to build it again offline: the shaders and the
// root signature by hash (their dumps carry the same names under
// RUXNUMD_SHADER_DUMP), and the whole description. Floats are printed as
// their bits. Only failures come here, so nothing of this is on a frame path.

#include "umd12.h"

static ULONG64 float_bits(float f)
{
	union {
		float f;
		UINT u;
	} v;

	v.f = f;
	return v.u;
}

static ULONG64 hash_of(const UMD12_SHADER *sh)
{
	return sh ? sh->hash : 0;
}

// Every pipeline made, one line, so its shaders can be paired offline with
// the root signature it was really made with.
void umd12_log_compute_made(const UMD12_ROOT_SIGNATURE *rs, const UMD12_SHADER *cs)
{
	if (umd_log_on())
		umd_logf("umd12 pso cs %X rootsig %X", hash_of(cs), rs ? rs->hash : 0);
}

void umd12_log_graphics_made(const UMD12_ROOT_SIGNATURE *rs, const UMD12_SHADER *const stages[5])
{
	if (umd_log_on())
		umd_logf("umd12 pso vs %X ps %X gs %X hs %X ds %X rootsig %X", hash_of(stages[0]),
			 hash_of(stages[1]), hash_of(stages[2]), hash_of(stages[3]), hash_of(stages[4]),
			 rs ? rs->hash : 0);
}

void umd12_log_compute_fail(HRESULT hr, const UMD12_ROOT_SIGNATURE *rs, const UMD12_SHADER *cs)
{
	char reason[1024];

	umd_inner_error_take(reason, sizeof(reason));
	umd_logf("umd12 FAIL CreateComputePipelineState hr=%x cs %X rootsig %X cs container %u reason: %s",
		 (ULONG64)(ULONG)hr, hash_of(cs), rs ? rs->hash : 0, (ULONG64)(cs ? cs->bytes : 0),
		 UMD_S(reason[0] ? reason : "(none from the inner device)"));
}

static void log_targets(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *gd)
{
	umd_logf("umd12   pso targets %u rtv %u %u %u %u %u %u %u %u dsv %u samples %u quality %u "
		 "mask %x topology %u strip cut %u",
		 (ULONG64)gd->NumRenderTargets, (ULONG64)gd->RTVFormats[0], (ULONG64)gd->RTVFormats[1],
		 (ULONG64)gd->RTVFormats[2], (ULONG64)gd->RTVFormats[3], (ULONG64)gd->RTVFormats[4],
		 (ULONG64)gd->RTVFormats[5], (ULONG64)gd->RTVFormats[6], (ULONG64)gd->RTVFormats[7],
		 (ULONG64)gd->DSVFormat, (ULONG64)gd->SampleDesc.Count, (ULONG64)gd->SampleDesc.Quality,
		 (ULONG64)gd->SampleMask, (ULONG64)gd->PrimitiveTopologyType, (ULONG64)gd->IBStripCutValue);
}

static void log_blend(const D3D12_BLEND_DESC *b, UINT targets)
{
	UINT i, n = b->IndependentBlendEnable ? targets : 1;

	umd_logf("umd12   pso blend alpha to coverage %u independent %u",
		 (ULONG64)b->AlphaToCoverageEnable, (ULONG64)b->IndependentBlendEnable);
	for (i = 0; i < n && i < 8; i++) {
		const D3D12_RENDER_TARGET_BLEND_DESC *t = &b->RenderTarget[i];

		umd_logf("umd12   pso blend rt %u enable %u src %u dst %u op %u src alpha %u dst alpha %u "
			 "op alpha %u logic enable %u logic op %u write mask %x",
			 (ULONG64)i, (ULONG64)t->BlendEnable, (ULONG64)t->SrcBlend, (ULONG64)t->DestBlend,
			 (ULONG64)t->BlendOp, (ULONG64)t->SrcBlendAlpha, (ULONG64)t->DestBlendAlpha,
			 (ULONG64)t->BlendOpAlpha, (ULONG64)t->LogicOpEnable, (ULONG64)t->LogicOp,
			 (ULONG64)t->RenderTargetWriteMask);
	}
}

static void log_raster(const D3D12_RASTERIZER_DESC *r)
{
	umd_logf("umd12   pso raster fill %u cull %u front ccw %u depth bias %u clamp %x slope %x "
		 "depth clip %u multisample %u aa lines %u forced samples %u conservative %u",
		 (ULONG64)r->FillMode, (ULONG64)r->CullMode, (ULONG64)r->FrontCounterClockwise,
		 (ULONG64)(UINT)r->DepthBias, float_bits(r->DepthBiasClamp),
		 float_bits(r->SlopeScaledDepthBias), (ULONG64)r->DepthClipEnable,
		 (ULONG64)r->MultisampleEnable, (ULONG64)r->AntialiasedLineEnable,
		 (ULONG64)r->ForcedSampleCount, (ULONG64)r->ConservativeRaster);
}

static void log_depth(const D3D12_DEPTH_STENCIL_DESC *d)
{
	const D3D12_DEPTH_STENCILOP_DESC *f = &d->FrontFace, *k = &d->BackFace;

	umd_logf("umd12   pso depth enable %u write %u func %u stencil %u read %x write %x "
		 "front %u %u %u %u back %u %u %u %u",
		 (ULONG64)d->DepthEnable, (ULONG64)d->DepthWriteMask, (ULONG64)d->DepthFunc,
		 (ULONG64)d->StencilEnable, (ULONG64)d->StencilReadMask, (ULONG64)d->StencilWriteMask,
		 (ULONG64)f->StencilFailOp, (ULONG64)f->StencilDepthFailOp, (ULONG64)f->StencilPassOp,
		 (ULONG64)f->StencilFunc, (ULONG64)k->StencilFailOp, (ULONG64)k->StencilDepthFailOp,
		 (ULONG64)k->StencilPassOp, (ULONG64)k->StencilFunc);
}

static void log_input_layout(const D3D12_INPUT_LAYOUT_DESC *il)
{
	UINT i;

	umd_logf("umd12   pso input elements %u", (ULONG64)il->NumElements);
	for (i = 0; i < il->NumElements; i++) {
		const D3D12_INPUT_ELEMENT_DESC *e = &il->pInputElementDescs[i];

		umd_logf("umd12   pso input %u %s %u format %u slot %u offset %u class %u step %u",
			 (ULONG64)i, UMD_S(e->SemanticName ? e->SemanticName : "?"),
			 (ULONG64)e->SemanticIndex, (ULONG64)e->Format, (ULONG64)e->InputSlot,
			 (ULONG64)e->AlignedByteOffset, (ULONG64)e->InputSlotClass,
			 (ULONG64)e->InstanceDataStepRate);
	}
}

// stages: vs, ps, gs, hs, ds, any of them NULL.
void umd12_log_graphics_fail(HRESULT hr, const D3D12_GRAPHICS_PIPELINE_STATE_DESC *gd,
			     const UMD12_ROOT_SIGNATURE *rs, const UMD12_SHADER *const stages[5])
{
	char reason[1024];

	umd_inner_error_take(reason, sizeof(reason));
	umd_logf("umd12 FAIL CreateGraphicsPipelineState hr=%x vs %X ps %X gs %X hs %X ds %X rootsig %X reason: %s",
		 (ULONG64)(ULONG)hr, hash_of(stages[0]), hash_of(stages[1]), hash_of(stages[2]),
		 hash_of(stages[3]), hash_of(stages[4]), rs ? rs->hash : 0,
		 UMD_S(reason[0] ? reason : "(none from the inner device)"));
	log_targets(gd);
	log_blend(&gd->BlendState, gd->NumRenderTargets);
	log_raster(&gd->RasterizerState);
	log_depth(&gd->DepthStencilState);
	log_input_layout(&gd->InputLayout);
}
