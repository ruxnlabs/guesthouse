// SPDX-License-Identifier: MIT
// clang -fobjc-arc -framework Foundation -framework Metal dxr_indirect_gpu.m -o indirect
// indirect ROOT/build/dxmt-win/gen/dxmt_indirect_expand.metallib
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <assert.h>

int main(int argc, char **argv)
{
	@autoreleasepool {
		assert(argc == 2);
		id<MTLDevice> device = MTLCreateSystemDefaultDevice();
		id<MTLCommandQueue> queue = [device newCommandQueue];
		NSError *error = nil;
		id<MTLLibrary> lib = [device newLibraryWithURL:[NSURL fileURLWithPath:@(argv[1])] error:&error];
		assert(lib);
		id<MTLFunction> fn = [lib newFunctionWithName:@"dxmt_indirect_expand"];
		assert(fn);
		id<MTLComputePipelineState> pso = [device newComputePipelineStateWithFunction:fn error:&error];
		if (!pso)
			NSLog(@"%@", error);
		assert(pso);
		id<MTLBuffer> data = [device newBufferWithLength:4096 options:MTLResourceStorageModeShared];
		uint32_t *args = data.contents, *count = args + 128, *params = args + 192;
		uint32_t *groups = args + 256, *roots = args + 320;
		uint32_t plan[] = {32, 4, 1, 24, 3, 8, 1, 1, 0, 3, 1, 0};
		memcpy(params, plan, sizeof(plan));
		*count = 3;
		for (unsigned i = 0; i != 4; ++i) {
			args[i * 32] = 100 + i;
			args[i * 32 + 24] = i == 1 ? 0xffffffffu : 17;
			args[i * 32 + 25] = 8;
			args[i * 32 + 26] = 2;
		}
		for (unsigned rays = 0; rays != 2; ++rays) {
			params[7] = rays;
			memset(groups, 0xcc, 12 * sizeof(*groups));
			memset(roots, 0, 32 * sizeof(*roots));
			id<MTLCommandBuffer> cb = [queue commandBuffer];
			id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
			[enc setComputePipelineState:pso];
			NSUInteger offsets[] = {0, 512, 768, 1024, 1280};
			for (unsigned i = 0; i != 5; ++i)
				[enc setBuffer:data offset:offsets[i] atIndex:i];
			[enc dispatchThreadgroups:MTLSizeMake(1,1,1) threadsPerThreadgroup:MTLSizeMake(64,1,1)];
			[enc endEncoding];
			[cb commit];
			[cb waitUntilCompleted];
			assert(cb.status == MTLCommandBufferStatusCompleted);
			for (unsigned i = 0; i != 4; ++i) {
				bool skip = i >= *count || (rays && i == 1);
				assert(groups[i*3] == (skip ? 0 : rays ? 2 : args[i*32+24]));
				assert(groups[i*3+1] == (skip ? 0 : rays ? 2 : 8));
				assert(groups[i*3+2] == (skip ? 0 : 2));
				assert(roots[i*8+3] == (skip ? 0 : 100 + i));
			}
		}
		puts("dispatch and ray dispatch dimensions, overflow, count and root updates passed");
	}
}
