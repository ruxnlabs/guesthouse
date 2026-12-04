// SPDX-License-Identifier: MIT
//
// d3d12more's indirect route groups (see d3d12more.c): the cubecopy,
// gssprite and tessinst tests again, their one draw made by ExecuteIndirect
// from arguments in a GPU buffer instead of DrawInstanced. The driver then
// reads the arguments on the GPU before it runs the route (a folded
// geometry shader's six layers, a geometry shader in compute, hull and
// domain shaders with two instances), so each group expects exactly what
// its direct twin does:
//   foldindirect   cubecopy: every one of the 6 slices all red
//   gsindirect     gssprite: 64 red pixels in the bottom-right quarter
//   tessindirect   tessinst: 256 red, 128 of them in the left half

#include "d3d12more.h"

int more_draw_indirect;

// DrawInstanced, or with more_draw_indirect the same draw through a
// one-command signature. The argument buffer is left to the end of the
// program (the list has to run before it may go).
void more_draw(struct ctx *c, ID3D12GraphicsCommandList *cl, UINT vertices, UINT instances, UINT start_vertex,
	       UINT start_instance)
{
	D3D12_INDIRECT_ARGUMENT_DESC arg;
	D3D12_COMMAND_SIGNATURE_DESC sd = { sizeof(D3D12_DRAW_ARGUMENTS), 1, &arg, 0 };
	D3D12_DRAW_ARGUMENTS draw = { vertices, instances, start_vertex, start_instance };
	ID3D12CommandSignature *sig;
	ID3D12Resource *args;
	void *p;

	memset(&arg, 0, sizeof(arg));
	arg.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
	if (!more_draw_indirect) {
		ID3D12GraphicsCommandList_DrawInstanced(cl, vertices, instances, start_vertex, start_instance);
		return;
	}
	if (FAILED(ID3D12Device_CreateCommandSignature(c->dev, &sd, NULL, &IID_ID3D12CommandSignature,
						       (void **)&sig)) ||
	    util_buffer(c, &util_upload_heap, sizeof(draw), D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
			&args) ||
	    FAILED(ID3D12Resource_Map(args, 0, NULL, &p))) {
		printf("indirect draw: signature or argument buffer not made\n");
		return;
	}
	memcpy(p, &draw, sizeof(draw));
	ID3D12Resource_Unmap(args, 0, NULL);
	ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 1, args, 0, NULL, 0);
}

int test_indirect_routes(struct ctx *c, const char *name)
{
	int failed;

	more_draw_indirect = 1;
	if (!strcmp(name, "foldindirect"))
		failed = test_draws(c, "cubecopy");
	else if (!strcmp(name, "gsindirect"))
		failed = test_draws(c, "gssprite");
	else
		failed = test_tessellation(c, "tessinst");
	more_draw_indirect = 0;
	return failed;
}
