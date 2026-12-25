/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#ifndef GH_SCREEN_METALFX_H
#define GH_SCREEN_METALFX_H

#import "screen_shim.h"
#import <Metal/Metal.h>

NS_ASSUME_NONNULL_BEGIN

@interface GHMetalFXLease : NSObject
@property (nonatomic, readonly, strong) id<MTLTexture> output;
@property (nonatomic, readonly, strong, nullable) id<MTLTexture> stagingInput;
@property (nonatomic, readonly) MTLPixelFormat stagingPixelFormat;
@property (nonatomic, readonly) BOOL needsStagingCopy;
@property (nonatomic, readonly) NSUInteger outputWidth;
@property (nonatomic, readonly) NSUInteger outputHeight;
- (void)encodeUpscaleWithSource:(id<MTLTexture>)source
                  commandBuffer:(id<MTLCommandBuffer>)commandBuffer;
@end

@interface GHMetalFXCache : NSObject
+ (BOOL)supportedOnDevice:(nullable id<MTLDevice>)device;
- (nullable instancetype)initWithDevice:(id<MTLDevice>)device;
- (nullable GHMetalFXLease *)acquireForInputTexture:(id<MTLTexture>)source
                                             format:(GHPixelFormat)format
                                        outputWidth:(NSUInteger)outputWidth
                                       outputHeight:(NSUInteger)outputHeight;
- (void)releaseLease:(nullable GHMetalFXLease *)lease;
- (void)reset;
@end

NS_ASSUME_NONNULL_END

#endif
