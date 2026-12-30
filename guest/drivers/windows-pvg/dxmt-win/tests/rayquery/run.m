// SPDX-License-Identifier: MIT
// Native host test of airconv's DXIL queries, independent of WDDM, the bridge and DXC.
// clang -fobjc-arc -framework Foundation -framework Metal run.m -o run
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <assert.h>
#include "../../pvg_dxr_pipeline.h"
#define KEY(s) pvg_dxr_selector(s, sizeof(s)-1)

static void submit(id<MTLCommandBuffer> cb)
{
	[cb commit];
	[cb waitUntilCompleted];
	if (cb.error)
		NSLog(@"%@", cb.error);
	assert(cb.status == MTLCommandBufferStatusCompleted);
}

static id<MTLAccelerationStructure> build(id<MTLCommandQueue> queue,
					  MTLAccelerationStructureDescriptor *desc)
{
	id<MTLDevice> device = queue.device;
	MTLAccelerationStructureSizes sizes = [device accelerationStructureSizesWithDescriptor:desc];
	id<MTLAccelerationStructure> as = [device newAccelerationStructureWithSize:sizes.accelerationStructureSize];
	id<MTLBuffer> scratch = [device newBufferWithLength:sizes.buildScratchBufferSize
						  options:MTLResourceStorageModePrivate];
	id<MTLCommandBuffer> cb = [queue commandBuffer];
	id<MTLAccelerationStructureCommandEncoder> enc = [cb accelerationStructureCommandEncoder];
	[enc buildAccelerationStructure:as descriptor:desc scratchBuffer:scratch scratchBufferOffset:0];
	[enc endEncoding];
	submit(cb);
	return as;
}

static id<MTLAccelerationStructure> triangles(id<MTLCommandQueue> queue, int test, id<MTLBuffer> data)
{
	const float tri[] = {8, 8, 0, 56, 8, 0, 32, 56, 0};
	const float square[] = {0, 0, 0, 64, 0, 0, 64, 64, 0, 0, 0, 0, 64, 64, 0, 0, 64, 0};
	const float layer[] = {0, 0, 1, 1, 0, 1, 0, 1, 1,
		0, 0, 0x1.000004p0f, 1, 0, 0x1.000004p0f, 0, 1, 0x1.000004p0f};
	const float reverse[] = {0, 0, 1, 1, 0, 1, 0, 1, 1,
		0, 1, 0x1.000004p0f, -1, 0, 0x1.000004p0f, 0, 0, 0x1.000004p0f};
	const float *v = test == 12 ? reverse : test >= 10 ? layer : test == 8 ? square : tri;
	NSUInteger bytes = test == 8 || test >= 11 ? sizeof(square) : sizeof(tri);
	if (data) {
		// Mirror winemetal's retained, self-relative triangle layout.
		uint64_t *words = data.contents;
		words[68] = 72;
		words[80] = words[88] = data.gpuAddress + 768;
		words[(768 + 64 + 40)/8] = 128;
		words[(768 + 64 + 48)/8] = 12;
		memcpy(words + 896/8, v, bytes);
	}
	MTLAccelerationStructureTriangleGeometryDescriptor *geo =
		[MTLAccelerationStructureTriangleGeometryDescriptor descriptor];
	geo.vertexBuffer = [queue.device newBufferWithBytes:v length:bytes options:MTLResourceStorageModeShared];
	geo.vertexFormat = MTLAttributeFormatFloat3;
	geo.vertexStride = 12;
	geo.triangleCount = bytes / 36;
	geo.opaque = !test;
	MTLPrimitiveAccelerationStructureDescriptor *desc = [MTLPrimitiveAccelerationStructureDescriptor descriptor];
	desc.geometryDescriptors = @[geo];
	return build(queue, desc);
}

static id<MTLAccelerationStructure> instance(id<MTLCommandQueue> queue, id<MTLAccelerationStructure> blas, bool two)
{
	MTLAccelerationStructureUserIDInstanceDescriptor inst[2] = {{.mask = 255, .userID = 123}};
	for (unsigned i = 0; i != 3; ++i)
		inst[0].transformationMatrix.columns[i].elements[i] = 1;
	inst[1] = inst[0];
	inst[1].transformationMatrix.columns[3].elements[2] = 0x1p-22f;
	MTLInstanceAccelerationStructureDescriptor *desc = [MTLInstanceAccelerationStructureDescriptor descriptor];
	desc.instanceDescriptorType = MTLAccelerationStructureInstanceDescriptorTypeUserID;
	desc.instanceDescriptorBuffer = [queue.device newBufferWithBytes:&inst length:sizeof(inst)
							       options:MTLResourceStorageModeShared];
	desc.instanceDescriptorStride = sizeof(inst[0]);
	desc.instanceCount = two ? 2 : 1;
	desc.instancedAccelerationStructures = @[blas];
	return build(queue, desc);
}

static void draw(id<MTLCommandQueue> queue, id<MTLLibrary> lib, id<MTLBuffer> data,
		 id<MTLAccelerationStructure> tlas, id<MTLAccelerationStructure> blas)
{
	id<MTLDevice> device = queue.device;
	assert(device.supportsRaytracingFromRender);
	NSError *error = nil;
	NSString *source = @"#include <metal_stdlib>\nusing namespace metal;\n"
		"vertex float4 full(uint i [[vertex_id]]) {"
		"return float4(i == 1 ? 3 : -1, i == 2 ? 3 : -1, 0, 1); }";
	id<MTLLibrary> vs = [device newLibraryWithSource:source options:nil error:&error];
	if (!vs)
		NSLog(@"%@", error);
	assert(vs);
	MTLRenderPipelineDescriptor *desc = [MTLRenderPipelineDescriptor new];
	desc.vertexFunction = [vs newFunctionWithName:@"full"];
	desc.fragmentFunction = [lib newFunctionWithName:@"ps_main"];
	desc.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
	id<MTLRenderPipelineState> pso = [device newRenderPipelineStateWithDescriptor:desc error:&error];
	if (!pso)
		NSLog(@"%@", error);
	assert(pso);
	MTLTextureDescriptor *target = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
										 width:64 height:64 mipmapped:NO];
	target.usage = MTLTextureUsageRenderTarget;
	MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
	pass.colorAttachments[0].texture = [device newTextureWithDescriptor:target];
	pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
	pass.colorAttachments[0].storeAction = MTLStoreActionDontCare;
	id<MTLCommandBuffer> cb = [queue commandBuffer];
	id<MTLRenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:pass];
	[enc setRenderPipelineState:pso];
	[enc useResource:blas usage:MTLResourceUsageRead stages:MTLRenderStageFragment];
	[enc useResource:tlas usage:MTLResourceUsageRead stages:MTLRenderStageFragment];
	[enc useResource:data usage:MTLResourceUsageRead | MTLResourceUsageWrite stages:MTLRenderStageFragment];
	[enc setFragmentBuffer:data offset:0 atIndex:0];
	[enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
	[enc endEncoding];
	submit(cb);
}

static void check(const uint32_t *p, const char *path)
{
	unsigned hits = 0, errors = 0;
	for (unsigned y = 0; y != 64; ++y) {
		for (unsigned x = 0; x != 64; ++x, p += 4) {
			bool inside = y >= 8 && y < 56 && abs((int)(2*x) - 63) * 2 < 111 - 2*(int)y;
			uint32_t expected[4] = {inside, inside ? 123 : 0, inside ? 37 : 0, inside ? 0x3f800000 : 0};
			if (memcmp(p, expected, sizeof(expected))) {
				if (errors++ < 4)
					fprintf(stderr, "%u,%u expected %d got %u %u %u %08x\n",
						x, y, inside, p[0], p[1], p[2], p[3]);
			}
			hits += p[0] == 1;
		}
	}
	printf("%s: %u hits, %u discrepancies of 4096 pixels\n", path, hits, errors);
	assert(!errors && hits == 1152);
}

// Empty global signature. The raygen record supplies both tables.
static void typed(id<MTLCommandQueue> queue, id<MTLLibrary> lib, id<MTLBuffer> data)
{
	id<MTLDevice> device = queue.device;
	MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Float
											   width:1 height:1 mipmapped:NO];
	desc.storageMode = MTLStorageModeShared;
	desc.usage = MTLTextureUsageShaderRead;
	id<MTLTexture> tiles[2];
	uint64_t *words = data.contents;
	for (unsigned i = 0; i < 2; ++i) {
		tiles[i] = [device newTextureWithDescriptor:desc];
		float red = i ? 0.75f : 0.25f;
		[tiles[i] replaceRegion:MTLRegionMake2D(0, 0, 1, 1) mipmapLevel:0 withBytes:&red bytesPerRow:4];
		words[32+i*4] = tiles[i].gpuResourceID._impl;
	}
	desc.width = desc.height = 64;
	desc.usage = MTLTextureUsageShaderWrite;
	id<MTLTexture> result = [device newTextureWithDescriptor:desc];
	MTLSamplerDescriptor *filter = [MTLSamplerDescriptor new];
	filter.supportArgumentBuffers = YES;
	__attribute__((objc_precise_lifetime)) id<MTLSamplerState> sampler = [device newSamplerStateWithDescriptor:filter];
	words[40] = result.gpuResourceID._impl;
	words[48] = words[49] = sampler.gpuResourceID._impl;
	words[50] = 0;
	words[0] = data.gpuAddress + 1024;
	words[128] = data.gpuAddress + 1152;
	words[129] = 64;
	words[139] = (64ull << 32) | 64;
	words[140] = 1;
	words[144] = KEY("Generate");
	words[148] = data.gpuAddress + 256;
	words[149] = data.gpuAddress + 384;
	NSError *error = nil;
	id<MTLComputePipelineState> pso = [device newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_main"]
									      error:&error];
	assert(pso);
	id<MTLCommandBuffer> cb = [queue commandBuffer];
	id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
	[enc setComputePipelineState:pso];
	[enc setBuffer:data offset:0 atIndex:0];
	for (unsigned i = 0; i < 2; ++i)
		[enc useResource:tiles[i] usage:MTLResourceUsageRead];
	[enc useResource:result usage:MTLResourceUsageWrite];
	[enc dispatchThreadgroups:MTLSizeMake(4,16,1) threadsPerThreadgroup:MTLSizeMake(16,4,1)];
	[enc endEncoding];
	submit(cb);
	float pixels[4096];
	[result getBytes:pixels bytesPerRow:256 fromRegion:MTLRegionMake2D(0,0,64,64) mipmapLevel:0];
	unsigned errors = 0;
	for (int i = 0; i < 4096; ++i)
		errors += pixels[i] != ((i & 1) ? 0.75f : 0.25f);
	printf("Local SRV array, sampler and UAV tables: %u discrepancies of 4096 pixels\n", errors);
	assert(!errors);
}

int main(int argc, char **argv)
{
	@autoreleasepool {
		assert(argc == 3 || argc == 5 || argc == 6 || argc == 8 || argc == 9 || argc == 10 || argc == 13 || argc == 14 || argc == 16 || argc == 17 || argc == 18 || argc == 20);
		id<MTLDevice> device = MTLCreateSystemDefaultDevice();
		assert(device.supportsRaytracing);
		id<MTLCommandQueue> queue = [device newCommandQueue];
		id<MTLAccelerationStructure> blas = triangles(queue, 0, nil);
		id<MTLAccelerationStructure> tlas = instance(queue, blas, false);
		id<MTLBuffer> data = [device newBufferWithLength:4096+64*64*16 options:MTLResourceStorageModeShared];
		uint64_t *words = data.contents;
		words[1] = data.gpuAddress + 4096;
		words[32] = data.gpuAddress + 512; // SRV descriptor table at byte 256
		words[65] = tlas.gpuResourceID._impl;
		words[72] = 37; // D3D12 instance contribution at byte 64
		for (int i = 1; i < argc; ++i) {
			words[0] = i % 2 ? words[32] : data.gpuAddress + 256;
			memset(words+512, 0xcc, 64*64*16);
			NSError *error = nil;
			NSURL *url = [NSURL fileURLWithPath:@(argv[i])];
			id<MTLLibrary> lib = [device newLibraryWithURL:url error:&error];
			if (!lib)
				NSLog(@"%@", error);
			assert(lib);
			if (i == 9) {
				typed(queue, lib, data);
				continue;
			}
			if (i == 19) {
				// Inline query, null SRV in a bound descriptor table.
				words[0] = data.gpuAddress + 256;
				words[32] = 0;
			} else if (i >= 5) {
				uint64_t va = data.gpuAddress;
				words[2] = va + 1024;
				uint64_t *desc = words + 128;
				desc[0] = va + 1152;
				desc[1] = i == 5 ? 32 : 64;
				desc[2] = va + 1216;
				desc[3] = 32;
				desc[4] = 32;
				desc[5] = va + 1280;
				desc[6] = 38 * 32;
				desc[7] = 32;
				desc[8] = va + 2560;
				desc[9] = i == 17 ? 128 : 64;
				desc[10] = 64;
				desc[11] = (64ull << 32) | 64;
				desc[12] = 1;
				words[1152/8] = KEY("Generate");
				words[1216/8] = KEY("Miss");
				words[(1280 + 37*32)/8] = KEY("Closest");
				words[2560/8] = i == 14 ? KEY("Same") : i == 15 ? KEY("Shifted") : KEY("Callable");
				words[2592/8] = i == 15 ? (37ull << 32) : 37;
				if (i == 17)
					words[2624/8] = KEY("Other");
				if (i >= 13) {
					blas = triangles(queue, 0, nil);
					tlas = instance(queue, blas, false);
					words[65] = tlas.gpuResourceID._impl;
					words[0] = i == 18 ? 0 : va + 512;
					words[1] = va + 4096;
				} else if (i == 8 || (i >= 10 && i <= 12)) {
					blas = triangles(queue, i, data);
					tlas = instance(queue, blas, i == 10);
					words[0] = va + 512;
					words[72] = (37ull << 32) | 37;
					words[1] = va + 4096;
					words[65] = tlas.gpuResourceID._impl;
					words[(1280 + 37*32)/8] = (uint64_t)KEY("Ignore") << 32;
				} else if (i >= 6) {
					// Global u0 is unbound. Only the local record can reach the output.
					words[0] = words[32];
					words[1] = 0;
					words[1184/8] = i == 6 ? words[32] : va + 256;
					words[1192/8] = i == 6 ? va + 4096 : 0;
					words[36] = va + 4096;
					words[37] = 64*64*16;
				}
			} else if (i > 2) {
				draw(queue, lib, data, tlas, blas);
				check((uint32_t *)(words + 512), argv[i]);
				continue;
			}
			id<MTLFunction> fn = [lib newFunctionWithName:@"cs_main"];
			assert(fn);
			id<MTLComputePipelineState> pso = [device newComputePipelineStateWithFunction:fn error:&error];
			if (!pso)
				NSLog(@"%@", error);
			assert(pso);
			id<MTLCommandBuffer> cb = [queue commandBuffer];
			id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
			[enc setComputePipelineState:pso];
			[enc useResource:blas usage:MTLResourceUsageRead];
			[enc useResource:tlas usage:MTLResourceUsageRead];
			[enc useResource:data usage:MTLResourceUsageRead | MTLResourceUsageWrite];
			[enc setBuffer:data offset:0 atIndex:0];
			MTLSize group = i >= 5 && i != 19 ? MTLSizeMake(16,4,1) : MTLSizeMake(8,8,1);
			[enc dispatchThreadgroups:MTLSizeMake(64/group.width,64/group.height,1) threadsPerThreadgroup:group];
			[enc endEncoding];
			submit(cb);
			if (i >= 18) {
				// A null scene misses. Both shaders write four zeroes for sky.
				const uint32_t *p = (uint32_t *)(words + 512);
				for (int j = 0; j < 4096 * 4; ++j)
					assert(p[j] == 0);
				fprintf(stderr, "%s: null scene, 4096 misses\n", argv[i]);
				continue;
			}
			if (i == 13) {
				uint32_t *p = (uint32_t *)(words + 512);
				for (int pixel = 0; pixel < 4096; ++pixel)
					if (p[pixel*4] == 31)
						p[pixel*4] = 1;
					else
						assert(p[pixel*4] == 0);
			} else if (i == 8 || (i >= 10 && i <= 12)) {
				const uint32_t *p = (uint32_t *)(words + 512);
				unsigned errors = 0;
				for (int pixel = 0; pixel < 4096; ++pixel)
					errors += p[pixel*4] != (i == 8 || (i == 12 && (pixel & 63) < 32) ? 1u : 2u);
				fprintf(stderr, "%s (%d): %u incorrect any-hit counts of 4096 pixels, interior %u, edge %u\n",
					argv[i], i, errors, p[0], p[128]);
				if (errors)
					return 1;
				continue;
			}
			check((uint32_t *)(words + 512), argv[i]);
		}
	}
	return 0;
}
