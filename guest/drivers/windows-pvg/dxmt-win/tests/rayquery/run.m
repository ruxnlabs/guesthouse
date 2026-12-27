// SPDX-License-Identifier: MIT
// Native host test of airconv's DXIL queries, independent of WDDM, the bridge and DXC.
// clang -fobjc-arc -framework Foundation -framework Metal run.m -o run
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <assert.h>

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

static id<MTLAccelerationStructure> triangle(id<MTLCommandQueue> queue)
{
	const float v[] = {8, 8, 0, 56, 8, 0, 32, 56, 0};
	MTLAccelerationStructureTriangleGeometryDescriptor *geo =
		[MTLAccelerationStructureTriangleGeometryDescriptor descriptor];
	geo.vertexBuffer = [queue.device newBufferWithBytes:v length:sizeof(v) options:MTLResourceStorageModeShared];
	geo.vertexFormat = MTLAttributeFormatFloat3;
	geo.vertexStride = 12;
	geo.triangleCount = 1;
	geo.opaque = YES;
	MTLPrimitiveAccelerationStructureDescriptor *desc = [MTLPrimitiveAccelerationStructureDescriptor descriptor];
	desc.geometryDescriptors = @[geo];
	return build(queue, desc);
}

static id<MTLAccelerationStructure> instance(id<MTLCommandQueue> queue, id<MTLAccelerationStructure> blas)
{
	MTLAccelerationStructureUserIDInstanceDescriptor inst = {.mask = 255, .userID = 123};
	for (unsigned i = 0; i != 3; ++i)
		inst.transformationMatrix.columns[i].elements[i] = 1;
	MTLInstanceAccelerationStructureDescriptor *desc = [MTLInstanceAccelerationStructureDescriptor descriptor];
	desc.instanceDescriptorType = MTLAccelerationStructureInstanceDescriptorTypeUserID;
	desc.instanceDescriptorBuffer = [queue.device newBufferWithBytes:&inst length:sizeof(inst)
							       options:MTLResourceStorageModeShared];
	desc.instanceDescriptorStride = sizeof(inst);
	desc.instanceCount = 1;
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

int main(int argc, char **argv)
{
	@autoreleasepool {
		assert(argc == 3 || argc == 5);
		id<MTLDevice> device = MTLCreateSystemDefaultDevice();
		assert(device.supportsRaytracing);
		id<MTLCommandQueue> queue = [device newCommandQueue];
		id<MTLAccelerationStructure> blas = triangle(queue);
		id<MTLAccelerationStructure> tlas = instance(queue, blas);
		id<MTLBuffer> data = [device newBufferWithLength:1024+64*64*16 options:MTLResourceStorageModeShared];
		uint64_t *words = data.contents;
		words[1] = data.gpuAddress + 1024;
		words[32] = data.gpuAddress + 512; // SRV descriptor table at byte 256
		words[65] = tlas.gpuResourceID._impl;
		words[72] = 37; // D3D12 instance contribution at byte 64
		for (int i = 1; i < argc; ++i) {
			words[0] = i % 2 ? words[32] : data.gpuAddress + 256;
			memset(words+128, 0xcc, 64*64*16);
			NSError *error = nil;
			NSURL *url = [NSURL fileURLWithPath:@(argv[i])];
			id<MTLLibrary> lib = [device newLibraryWithURL:url error:&error];
			if (!lib)
				NSLog(@"%@", error);
			assert(lib);
			if (i > 2) {
				draw(queue, lib, data, tlas, blas);
				check((uint32_t *)(words + 128), argv[i]);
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
			[enc dispatchThreadgroups:MTLSizeMake(8,8,1) threadsPerThreadgroup:MTLSizeMake(8,8,1)];
			[enc endEncoding];
			submit(cb);
			check((uint32_t *)(words + 128), argv[i]);
		}
	}
	return 0;
}
