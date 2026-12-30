// SPDX-License-Identifier: MIT
// Run from dxmt-win on a Mac with Metal, after the two CPU tests.
// clang -fobjc-arc -framework Foundation -framework Metal tests/dxr_prepare_gpu.m -o prepare
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <assert.h>

static void run(id<MTLDevice> device, id<MTLLibrary> library, id<MTLBuffer> data,
		NSString *name, const uint64_t *params, NSUInteger length, NSUInteger count)
{
	NSError *error = nil;
	id<MTLFunction> fn = [library newFunctionWithName:name];
	assert(fn);
	id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithFunction:fn error:&error];
	if (!pipeline)
		NSLog(@"%@", error);
	assert(pipeline);
	id<MTLCommandQueue> queue = [device newCommandQueue];
	id<MTLCommandBuffer> cb = [queue commandBuffer];
	id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
	[enc setComputePipelineState:pipeline];
	[enc useResource:data usage:MTLResourceUsageRead | MTLResourceUsageWrite];
	[enc setBytes:params length:length atIndex:0];
	[enc dispatchThreads:MTLSizeMake(count, 1, 1) threadsPerThreadgroup:MTLSizeMake(32, 1, 1)];
	[enc endEncoding];
	[cb commit];
	[cb waitUntilCompleted];
	if (cb.error)
		NSLog(@"%@", cb.error);
	assert(cb.status == MTLCommandBufferStatusCompleted);
}

int main(void)
{
	@autoreleasepool {
		NSError *error = nil;
		id<MTLDevice> device = MTLCreateSystemDefaultDevice();
		assert(device);
		NSString *source = [NSString stringWithContentsOfFile:@"helpers/ruxn_dxr.metal"
							  encoding:NSUTF8StringEncoding error:&error];
		MTLCompileOptions *opts = [MTLCompileOptions new];
		opts.languageVersion = MTLLanguageVersion3_1;
		id<MTLLibrary> library = [device newLibraryWithSource:source options:opts error:&error];
		if (!library)
			NSLog(@"%@", error);
		assert(library);
		id<MTLBuffer> data = [device newBufferWithLength:4096 options:MTLResourceStorageModeShared];
		uint64_t gpu = data.gpuAddress;
		uint32_t *words = data.contents;
		uint32_t *src = words + 64, *out = words + 128;
		for (unsigned i = 0; i < 12; ++i)
			src[i] = i + 1;
		src[12] = 0x7f123456;
		src[13] = 0x05876543;
		*(uint64_t *)(src + 14) = gpu + 768;
		*(uint64_t *)(words + 192) = 0x1234567887654321ull;
		uint64_t params[] = {gpu, gpu + 256, gpu + 512, 5, 6, 4096, (1ull << 32) | 2, 0};
		run(device, library, data, @"ruxn_rt_prepare", params, sizeof(params), 1);
		assert(words[0] == 5 && words[2] == 6 && words[4] == 4096 && words[6] == 2 && words[7] == 2);
		assert(words[16] == 0x876543);
		const uint32_t expected[] = {1, 5, 9, 2, 6, 10, 3, 7, 11, 4, 8, 12, 5, 127,
					     0x876543, 0x123456, 0x87654321, 0x12345678};
		assert(!memcmp(out, expected, sizeof(expected)));
		uint64_t repack[] = {gpu + 257, gpu + 1024, (4ull << 32) | 3, 3};
		run(device, library, data, @"ruxn_rt_repack", repack, sizeof(repack), 3);
		for (unsigned i = 0; i < 3; i++)
			assert(!memcmp((char *)(words + 256) + 3*i, (char *)(src + i) + 1, 3));
		uint64_t size[] = {gpu + 1280, 68, 0};
		run(device, library, data, @"ruxn_rt_size", size, sizeof(size), 1);
		assert(*(uint64_t *)(words + 320) == 68);
		NSLog(@"%@ passed DXR preparation, repack and size", device.name);
	}
	return 0;
}
