// SPDX-License-Identifier: MIT
//
// What the frame trace keeps of pipelines and root signatures (only under
// RUXNUMD_TRACE_FRAME): a pipeline's shaders by the hashes the log and the
// shader dump name them by (<hash>-vs_6_x.dxbc and so on under
// RUXNUMD_SHADER_DUMP), its blend, depth and stencil, samples and topology;
// a root signature's descriptor tables, to say which textures a pixel
// stage's tables name.

#include "umd12_trace_internal.h"

void umd12_tr_rs_made(UMD12_ROOT_SIGNATURE *rs, const D3D12_ROOT_SIGNATURE_DESC1 *desc)
{
	struct umd12_tr_rs *t;
	UINT i, j, ranges = 0, params;

	if (!umd12_trace_on || !rs || !desc)
		return;
	params = desc->NumParameters < TR_TABLES ? desc->NumParameters : TR_TABLES;
	for (i = 0; i < params; i++)
		if (desc->pParameters[i].ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE)
			ranges += desc->pParameters[i].DescriptorTable.NumDescriptorRanges;
	t = umd_alloc(sizeof(*t) + ranges * sizeof(t->range[0]));
	if (!t)
		return;
	t->hash = rs->hash;
	t->params = params;
	for (i = 0; i < params; i++) {
		const D3D12_ROOT_PARAMETER1 *p = &desc->pParameters[i];

		t->param[i].type = p->ParameterType;
		t->param[i].visibility = p->ShaderVisibility;
		t->param[i].first_range = t->ranges;
		if (p->ParameterType != D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE)
			continue;
		t->param[i].ranges = p->DescriptorTable.NumDescriptorRanges;
		for (j = 0; j < p->DescriptorTable.NumDescriptorRanges; j++) {
			const D3D12_DESCRIPTOR_RANGE1 *r = &p->DescriptorTable.pDescriptorRanges[j];
			struct umd12_tr_range *to = &t->range[t->ranges++];

			to->type = r->RangeType;
			to->count = r->NumDescriptors;
			to->base = r->BaseShaderRegister;
			to->space = r->RegisterSpace;
			to->offset = r->OffsetInDescriptorsFromTableStart;
		}
	}
	rs->trace = t;
}

void umd12_tr_rs_gone(UMD12_ROOT_SIGNATURE *rs)
{
	if (rs && rs->trace) {
		umd_free(rs->trace);
		rs->trace = NULL;
	}
}

void umd12_tr_pso_made(UMD12_PIPELINE_STATE *pso, const UMD12_ROOT_SIGNATURE *rs, const UMD12_SHADER *cs,
		       const D3D12_GRAPHICS_PIPELINE_STATE_DESC *gd, const UMD12_SHADER *const stages[5])
{
	struct umd12_tr_pso *t;
	UINT i;

	if (!umd12_trace_on || !pso)
		return;
	t = umd_alloc(sizeof(*t));
	if (!t)
		return;
	t->rs_hash = rs ? rs->hash : 0;
	if (cs) {
		t->compute = TRUE;
		t->cs = cs->hash;
	} else if (gd && stages) {
		t->vs = stages[0] ? stages[0]->hash : 0;
		t->ps = stages[1] ? stages[1]->hash : 0;
		t->gs = stages[2] ? stages[2]->hash : 0;
		t->hs = stages[3] ? stages[3]->hash : 0;
		t->ds = stages[4] ? stages[4]->hash : 0;
		for (i = 0; i < 8; i++) {
			t->blend[i] = gd->BlendState.RenderTarget[i];
			t->rtv[i] = (USHORT)gd->RTVFormats[i];
		}
		t->independent = gd->BlendState.IndependentBlendEnable;
		t->alpha_to_coverage = gd->BlendState.AlphaToCoverageEnable;
		t->depth = gd->DepthStencilState;
		t->samples = gd->SampleDesc.Count;
		t->topology = gd->PrimitiveTopologyType;
		t->targets = gd->NumRenderTargets;
		t->cull = gd->RasterizerState.CullMode;
		t->fill = gd->RasterizerState.FillMode;
		t->dsv = (USHORT)gd->DSVFormat;
	}
	pso->trace = t;
}

void umd12_tr_pso_gone(UMD12_PIPELINE_STATE *pso)
{
	if (pso && pso->trace) {
		umd_free(pso->trace);
		pso->trace = NULL;
	}
}

// Appends with the logger's format to out (size bytes in all).
#define ADD(...)	(n += umd_sformat(out + n, size - n, __VA_ARGS__))

void umd12_tr_say_pso(char *out, UINT size, const struct umd12_tr_pso *p)
{
	UINT n = 0, i;

	if (!size)
		return;
	out[0] = 0;
	if (!p) {
		umd_sformat(out, size, "(a pipeline made before the trace was on, or none)");
		return;
	}
	if (p->compute) {
		umd_sformat(out, size, "compute cs %X (dump %X-cs_*.dxbc), root signature %X", p->cs, p->cs, p->rs_hash);
		return;
	}
	ADD("graphics vs %X ps %X", p->vs, p->ps);
	if (p->gs || p->hs || p->ds)
		ADD(" gs %X hs %X ds %X", p->gs, p->hs, p->ds);
	ADD(" (dump <hash>-<stage>_*.dxbc), root signature %X; topology type %u, samples %u, cull %u fill %u",
	    p->rs_hash, (ULONG64)p->topology, (ULONG64)p->samples, (ULONG64)p->cull, (ULONG64)p->fill);
	for (i = 0; i < p->targets && i < 8 && n < size; i++) {
		const D3D12_RENDER_TARGET_BLEND_DESC *b = &p->blend[p->independent ? i : 0];

		ADD("; rt%u fmt %u mask %x", (ULONG64)i, (ULONG64)p->rtv[i], (ULONG64)b->RenderTargetWriteMask);
		if (b->BlendEnable)
			ADD(" blend %u %u op %u / %u %u op %u", (ULONG64)b->SrcBlend, (ULONG64)b->DestBlend,
			    (ULONG64)b->BlendOp, (ULONG64)b->SrcBlendAlpha, (ULONG64)b->DestBlendAlpha,
			    (ULONG64)b->BlendOpAlpha);
		else
			ADD(" no blend");
		if (b->LogicOpEnable)
			ADD(" logic op %u", (ULONG64)b->LogicOp);
	}
	if (p->alpha_to_coverage)
		ADD("; alpha to coverage");
	ADD("; dsv fmt %u depth %u func %u write %u stencil %u", (ULONG64)p->dsv, (ULONG64)p->depth.DepthEnable,
	    (ULONG64)p->depth.DepthFunc, (ULONG64)p->depth.DepthWriteMask, (ULONG64)p->depth.StencilEnable);
	if (p->depth.StencilEnable)
		ADD(" (read %x write %x, front func %u pass %u, back func %u pass %u)",
		    (ULONG64)p->depth.StencilReadMask, (ULONG64)p->depth.StencilWriteMask,
		    (ULONG64)p->depth.FrontFace.StencilFunc, (ULONG64)p->depth.FrontFace.StencilPassOp,
		    (ULONG64)p->depth.BackFace.StencilFunc, (ULONG64)p->depth.BackFace.StencilPassOp);
}
