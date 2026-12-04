// SPDX-License-Identifier: MIT
//
// One Direct3D 12 frame traced, a diagnostic: RUXNUMD_TRACE_FRAME=N traces
// the frame that ends at the Nth present, and again every N presents, into
// the RUXNUMD_LOG log. For that frame:
//   - every call of every command list, in the order the lists were
//     executed (umd12_trace_rec.c records them, umd12_trace.c writes them
//     at ExecuteCommandLists, each list submitted and drained on its own so
//     that winemetal's lines about it follow it);
//   - after the frame, five texels and a 16 x 16 grid count of non-zero
//     texels of every resource drawn or copied into, and five texels of the
//     textures bound to each pipeline's pixel stage (umd12_trace_read.c);
//   - winemetal says every command it dropped or refused while the frame is
//     traced, not only the first of the run (RuxnTraceFrame).
// Resources are named as the creation log names them: the driver's resource
// (hres) and its inner resource. A view also names the inner resource it
// was made over, which is what DXMT draws into.
//
// The frame statistics (RUXNUMD_FRAME_STATS=1) use the same following of
// descriptors to say, per frame, how many draws aimed at the presented
// resource and which resource was drawn into most.
//
// With neither switch nothing here runs: umd12_views_on is false and every
// hook in the command list is behind it.

#ifndef RUXNWDDM_UMD12_TRACE_H
#define RUXNWDDM_UMD12_TRACE_H

#include "umd12.h"

// What a descriptor holds, as far as the trace needs it (umd12_trace_views.c).
enum umd12_view_kind {
	UMD12_VIEW_NONE, UMD12_VIEW_SRV, UMD12_VIEW_UAV, UMD12_VIEW_RTV, UMD12_VIEW_DSV, UMD12_VIEW_OTHER
};

typedef struct umd12_view {
	UMD12_RESOURCE *r;		// the driver's resource (hres in the creation log)
	ID3D12Resource *inner;		// the inner resource the view was made over
	USHORT format;			// the view's format
	UCHAR kind;			// an enum umd12_view_kind
	UCHAR mip;
	UINT slice;
} UMD12_VIEW;

extern BOOL umd12_views_on;		// RUXNUMD_TRACE_FRAME or RUXNUMD_FRAME_STATS
extern BOOL umd12_trace_on;		// RUXNUMD_TRACE_FRAME
extern volatile LONG umd12_trace_window;	// the frame being traced, 0 when none

// umd12_trace_views.c: descriptors followed in a shadow of each heap.
void umd12_views_init(void);
void umd12_views_heap_made(const UMD12_DESCRIPTOR_HEAP *dh, UINT count, BOOL shader_visible);
void umd12_views_heap_gone(const UMD12_DESCRIPTOR_HEAP *dh);
void umd12_views_set(SIZE_T cpu, UINT kind, UMD12_RESOURCE *r, UINT format, UINT mip, UINT slice);
void umd12_views_copy(SIZE_T dst, UINT dst_index, SIZE_T src, UINT src_index, UINT count);
void umd12_views_copy_ranges(UINT num_dst, const D3D12DDI_CPU_DESCRIPTOR_HANDLE *dst_starts, const UINT *dst_sizes,
			     UINT num_src, const D3D12DDI_CPU_DESCRIPTOR_HANDLE *src_starts, const UINT *src_sizes);
BOOL umd12_views_at_cpu(SIZE_T cpu, UINT index, UMD12_VIEW *out);
BOOL umd12_views_at_gpu(UINT64 gpu, UINT index, UMD12_VIEW *out, UINT *heap_index);

// umd12_trace_pso.c: what a pipeline and a root signature are, kept when
// the trace is on.
struct umd12_tr_pso;
struct umd12_tr_rs;
void umd12_tr_rs_made(UMD12_ROOT_SIGNATURE *rs, const D3D12_ROOT_SIGNATURE_DESC1 *desc);
void umd12_tr_rs_gone(UMD12_ROOT_SIGNATURE *rs);
void umd12_tr_pso_made(UMD12_PIPELINE_STATE *pso, const UMD12_ROOT_SIGNATURE *rs, const UMD12_SHADER *cs,
		       const D3D12_GRAPHICS_PIPELINE_STATE_DESC *gd, const UMD12_SHADER *const stages[5]);
void umd12_tr_pso_gone(UMD12_PIPELINE_STATE *pso);

// umd12_trace_rec.c: the command list's calls, recorded (record) and
// followed (the targets, for the statistics too).
void umd12_tr_reset(UMD12_COMMAND_LIST *cl);
void umd12_tr_list_gone(UMD12_COMMAND_LIST *cl);
void umd12_tr_targets(UMD12_COMMAND_LIST *cl, UINT count, const D3D12DDI_CPU_DESCRIPTOR_HANDLE *rtvs, BOOL single,
		      const D3D12DDI_CPU_DESCRIPTOR_HANDLE *dsv);
void umd12_tr_draw(UMD12_COMMAND_LIST *cl, BOOL indexed, UINT count, UINT instances, UINT start, INT base,
		   UINT first_instance);
void umd12_tr_indirect(UMD12_COMMAND_LIST *cl, UINT max_count);
void umd12_tr_dispatch(UMD12_COMMAND_LIST *cl, UINT x, UINT y, UINT z);
void umd12_tr_pso_set(UMD12_COMMAND_LIST *cl, UMD12_PIPELINE_STATE *pso);
void umd12_tr_root_sig(UMD12_COMMAND_LIST *cl, BOOL compute, UMD12_ROOT_SIGNATURE *rs);
void umd12_tr_table(UMD12_COMMAND_LIST *cl, BOOL compute, UINT index, UINT64 gpu);
void umd12_tr_heaps(UMD12_COMMAND_LIST *cl, UINT count, const D3D12DDI_HDESCRIPTORHEAP *heaps);
void umd12_tr_viewports(UMD12_COMMAND_LIST *cl, UINT count, const D3D12_VIEWPORT *vps);
void umd12_tr_scissors(UMD12_COMMAND_LIST *cl, UINT count, const D3D12_RECT *rects);
void umd12_tr_topology(UMD12_COMMAND_LIST *cl, UINT topology);
void umd12_tr_clear_rtv(UMD12_COMMAND_LIST *cl, SIZE_T cpu, const FLOAT color[4], UINT rects);
void umd12_tr_clear_dsv(UMD12_COMMAND_LIST *cl, SIZE_T cpu, UINT flags, FLOAT depth, UINT stencil, UINT rects);
void umd12_tr_copy_texture(UMD12_COMMAND_LIST *cl, const D3D12_TEXTURE_COPY_LOCATION *dst,
			   const D3D12_TEXTURE_COPY_LOCATION *src, UMD12_RESOURCE *dr, UMD12_RESOURCE *sr, UINT x,
			   UINT y, UINT z, const D3D12_BOX *box);
void umd12_tr_copy_resource(UMD12_COMMAND_LIST *cl, const char *what, UMD12_RESOURCE *dst, UINT dst_sub,
			    UMD12_RESOURCE *src, UINT src_sub, UINT format);
void umd12_tr_copy_buffer(UMD12_COMMAND_LIST *cl, UMD12_RESOURCE *dst, UINT64 dst_offset, UMD12_RESOURCE *src,
			  UINT64 src_offset, UINT64 bytes);
void umd12_tr_barriers(UMD12_COMMAND_LIST *cl, UINT count, const D3D12DDIARG_RESOURCE_BARRIER_0022 *barriers);
void umd12_tr_note(UMD12_COMMAND_LIST *cl, const char *what);
void umd12_tr_present_line(UMD12_COMMAND_LIST *cl, UMD12_RESOURCE *src, UMD12_RESOURCE *dst);

// umd12_trace.c: the window, the frame's sets, the execution and the
// present.
void umd12_trace_init(void);
BOOL umd12_tr_execute(UMD12_COMMAND_QUEUE *q, UINT count, UMD12_COMMAND_LIST *const *lists);
void umd12_tr_present(UMD12_COMMAND_LIST *cl, UMD12_COMMAND_QUEUE *q, UMD12_RESOURCE *src, UMD12_RESOURCE *dst, LONG frame,
		      BOOL say_stats);
void umd12_tr_resource_gone(UMD12_RESOURCE *r);
void umd12_tr_rotated(UINT count, void *const *resources);

#endif
