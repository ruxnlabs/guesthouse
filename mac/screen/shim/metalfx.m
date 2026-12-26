/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import "metalfx.h"

#import <IOSurface/IOSurface.h>
#import <MetalFX/MetalFX.h>
#import <os/lock.h>
#import <string.h>

static const NSUInteger kGHMetalFXPoolSize = 3;
static const NSUInteger kGHMetalFXMinDim = 16;
static const NSUInteger kGHMetalFXMaxDim = 8192;

typedef struct {
    NSUInteger inputWidth;
    NSUInteger inputHeight;
    NSUInteger outputWidth;
    NSUInteger outputHeight;
    MTLPixelFormat inputFormat;
    MTLPixelFormat outputFormat;
    MTLFXSpatialScalerColorProcessingMode colorMode;
} GHMetalFXKey;

static inline BOOL gh_metalfx_key_equal(GHMetalFXKey a, GHMetalFXKey b) {
    return a.inputWidth == b.inputWidth &&
           a.inputHeight == b.inputHeight &&
           a.outputWidth == b.outputWidth &&
           a.outputHeight == b.outputHeight &&
           a.inputFormat == b.inputFormat &&
           a.outputFormat == b.outputFormat &&
           a.colorMode == b.colorMode;
}

static GHMetalFXKey gh_metalfx_make_key(
    GHPixelFormat fmt,
    NSUInteger inW,
    NSUInteger inH,
    NSUInteger outW,
    NSUInteger outH
) {
    GHMetalFXKey key;
    key.inputWidth = inW;
    key.inputHeight = inH;
    key.outputWidth = outW;
    key.outputHeight = outH;
    switch (fmt) {
    case GH_FMT_RGHA16F:
        key.inputFormat = MTLPixelFormatRGBA16Float;
        key.outputFormat = MTLPixelFormatRGBA16Float;
        key.colorMode = MTLFXSpatialScalerColorProcessingModeHDR;
        break;
    case GH_FMT_PQ10:
        key.inputFormat = MTLPixelFormatRGBA16Float;
        key.outputFormat = MTLPixelFormatRGBA16Float;
        key.colorMode = MTLFXSpatialScalerColorProcessingModePerceptual;
        break;
    case GH_FMT_BGRA8:
    default:
        key.inputFormat = MTLPixelFormatBGRA8Unorm;
        key.outputFormat = MTLPixelFormatBGRA8Unorm;
        key.colorMode = MTLFXSpatialScalerColorProcessingModePerceptual;
        break;
    }
    return key;
}

@interface GHMetalFXSlot : NSObject
@property (nonatomic, strong) id<MTLFXSpatialScaler> scaler;
@property (nonatomic, strong, nullable) id<MTLTexture> stagingInput;
@property (nonatomic, strong) id<MTLTexture> output;
@property (nonatomic, assign) BOOL inFlight;
@end

@implementation GHMetalFXSlot
@end

@interface GHMetalFXLease ()
@property (nonatomic, strong) id<MTLFXSpatialScaler> scaler;
@property (nonatomic, strong) id<MTLTexture> output;
@property (nonatomic, strong, nullable) id<MTLTexture> stagingInput;
@property (nonatomic, assign) MTLPixelFormat stagingPixelFormat;
@property (nonatomic, assign) BOOL needsStagingCopy;
@property (nonatomic, assign) NSUInteger outputWidth;
@property (nonatomic, assign) NSUInteger outputHeight;
@property (nonatomic, assign) NSUInteger slotIndex;
@property (nonatomic, assign) uint64_t generation;
@end

@implementation GHMetalFXLease

- (void)encodeUpscaleWithSource:(id<MTLTexture>)source
                  commandBuffer:(id<MTLCommandBuffer>)commandBuffer {
    id<MTLTexture> colorInput = _needsStagingCopy ? _stagingInput : source;
    if (!colorInput || !_output || !_scaler) return;
    _scaler.colorTexture = colorInput;
    _scaler.inputContentWidth = colorInput.width;
    _scaler.inputContentHeight = colorInput.height;
    _scaler.outputTexture = _output;
    [_scaler encodeToCommandBuffer:commandBuffer];
}

@end

@implementation GHMetalFXCache {
    os_unfair_lock _lock;
    id<MTLDevice> _device;
    BOOL _hasKey;
    GHMetalFXKey _key;
    BOOL _hasFailedKey;
    GHMetalFXKey _failedKey;
    uint64_t _generation;
    NSMutableArray<GHMetalFXSlot *> *_slots;
}

+ (BOOL)supportedOnDevice:(nullable id<MTLDevice>)device {
    if (!device) return NO;
    return [MTLFXSpatialScalerDescriptor supportsDevice:device];
}

- (nullable instancetype)initWithDevice:(id<MTLDevice>)device {
    if (!device || ![GHMetalFXCache supportedOnDevice:device]) return nil;
    self = [super init];
    if (!self) return nil;
    _lock = OS_UNFAIR_LOCK_INIT;
    _device = device;
    _slots = [NSMutableArray arrayWithCapacity:kGHMetalFXPoolSize];
    return self;
}

- (nullable GHMetalFXSlot *)buildSlotForKey:(GHMetalFXKey)key {
    MTLFXSpatialScalerDescriptor *desc = [[MTLFXSpatialScalerDescriptor alloc] init];
    desc.inputWidth = key.inputWidth;
    desc.inputHeight = key.inputHeight;
    desc.outputWidth = key.outputWidth;
    desc.outputHeight = key.outputHeight;
    desc.colorTextureFormat = key.inputFormat;
    desc.outputTextureFormat = key.outputFormat;
    desc.colorProcessingMode = key.colorMode;

    id<MTLFXSpatialScaler> scaler = [desc newSpatialScalerWithDevice:_device];
    if (!scaler) return nil;

    MTLTextureDescriptor *outDesc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:key.outputFormat
                                                           width:key.outputWidth
                                                          height:key.outputHeight
                                                       mipmapped:NO];
    outDesc.storageMode = MTLStorageModePrivate;
    outDesc.usage = scaler.outputTextureUsage | MTLTextureUsageShaderRead;
    id<MTLTexture> outTex = [_device newTextureWithDescriptor:outDesc];
    if (!outTex) return nil;

    GHMetalFXSlot *slot = [[GHMetalFXSlot alloc] init];
    slot.scaler = scaler;
    slot.output = outTex;
    slot.stagingInput = nil;
    slot.inFlight = NO;
    return slot;
}

- (nullable id<MTLTexture>)ensureStagingInputForSlot:(GHMetalFXSlot *)slot key:(GHMetalFXKey)key {
    if (slot.stagingInput) return slot.stagingInput;
    MTLTextureDescriptor *inDesc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:key.inputFormat
                                                           width:key.inputWidth
                                                          height:key.inputHeight
                                                       mipmapped:NO];
    inDesc.storageMode = MTLStorageModePrivate;
    inDesc.usage = slot.scaler.colorTextureUsage | MTLTextureUsageRenderTarget;
    slot.stagingInput = [_device newTextureWithDescriptor:inDesc];
    return slot.stagingInput;
}

- (nullable GHMetalFXLease *)acquireForInputTexture:(id<MTLTexture>)source
                                             format:(GHPixelFormat)format
                                        outputWidth:(NSUInteger)outputWidth
                                       outputHeight:(NSUInteger)outputHeight {
    if (!source) return nil;
    NSUInteger inW = source.width;
    NSUInteger inH = source.height;
    if (inW < kGHMetalFXMinDim || inH < kGHMetalFXMinDim) return nil;
    if (outputWidth < inW || outputHeight < inH) return nil;
    if (outputWidth == inW && outputHeight == inH) return nil;
    if (outputWidth > kGHMetalFXMaxDim || outputHeight > kGHMetalFXMaxDim) return nil;

    GHMetalFXKey want = gh_metalfx_make_key(format, inW, inH, outputWidth, outputHeight);

    os_unfair_lock_lock(&_lock);
    if (_hasFailedKey && gh_metalfx_key_equal(_failedKey, want)) {
        os_unfair_lock_unlock(&_lock);
        return nil;
    }

    if (!_hasKey || !gh_metalfx_key_equal(_key, want)) {
        [_slots removeAllObjects];
        _generation += 1;
        _hasKey = NO;
        _hasFailedKey = NO;

        NSMutableArray<GHMetalFXSlot *> *built = [NSMutableArray arrayWithCapacity:kGHMetalFXPoolSize];
        for (NSUInteger i = 0; i < kGHMetalFXPoolSize; i++) {
            GHMetalFXSlot *slot = [self buildSlotForKey:want];
            if (!slot) {
                _hasFailedKey = YES;
                _failedKey = want;
                os_unfair_lock_unlock(&_lock);
                return nil;
            }
            [built addObject:slot];
        }
        _slots = built;
        _key = want;
        _hasKey = YES;
    }

    NSUInteger freeIdx = NSNotFound;
    for (NSUInteger i = 0; i < _slots.count; i++) {
        if (!_slots[i].inFlight) {
            freeIdx = i;
            break;
        }
    }
    if (freeIdx == NSNotFound) {
        os_unfair_lock_unlock(&_lock);
        return nil;
    }

    GHMetalFXSlot *slot = _slots[freeIdx];
    MTLTextureUsage reqUsage = slot.scaler.colorTextureUsage;
    BOOL directOk = (source.pixelFormat == want.inputFormat) &&
                    ((source.usage & reqUsage) == reqUsage);
    id<MTLTexture> staging = nil;
    if (!directOk) {
        staging = [self ensureStagingInputForSlot:slot key:want];
        if (!staging) {
            os_unfair_lock_unlock(&_lock);
            return nil;
        }
    }

    slot.inFlight = YES;
    GHMetalFXLease *lease = [[GHMetalFXLease alloc] init];
    lease.scaler = slot.scaler;
    lease.output = slot.output;
    lease.stagingInput = staging;
    lease.stagingPixelFormat = want.inputFormat;
    lease.needsStagingCopy = !directOk;
    lease.outputWidth = want.outputWidth;
    lease.outputHeight = want.outputHeight;
    lease.slotIndex = freeIdx;
    lease.generation = _generation;
    os_unfair_lock_unlock(&_lock);
    return lease;
}

- (void)releaseLease:(nullable GHMetalFXLease *)lease {
    if (!lease) return;
    os_unfair_lock_lock(&_lock);
    if (lease.generation == _generation && lease.slotIndex < _slots.count) {
        _slots[lease.slotIndex].inFlight = NO;
    }
    os_unfair_lock_unlock(&_lock);
}

- (void)reset {
    os_unfair_lock_lock(&_lock);
    [_slots removeAllObjects];
    _hasKey = NO;
    _hasFailedKey = NO;
    _generation += 1;
    os_unfair_lock_unlock(&_lock);
}

@end

bool gh_screen_metalfx_supported(void) {
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        return [GHMetalFXCache supportedOnDevice:dev] ? true : false;
    }
}

static int test_upscale_bgra_iosurface(id<MTLDevice> dev, id<MTLCommandQueue> queue, GHMetalFXCache *cache) {
    const NSUInteger inW = 1280, inH = 720;
    const NSUInteger outW = 2560, outH = 1440;
    NSDictionary *props = @{
        (__bridge NSString *)kIOSurfaceWidth: @(inW),
        (__bridge NSString *)kIOSurfaceHeight: @(inH),
        (__bridge NSString *)kIOSurfaceBytesPerElement: @4,
        (__bridge NSString *)kIOSurfaceBytesPerRow: @(inW * 4),
        (__bridge NSString *)kIOSurfaceAllocSize: @(inW * inH * 4),
        (__bridge NSString *)kIOSurfacePixelFormat: @((uint32_t)0x42475241u), // 'BGRA'
    };
    IOSurfaceRef surf = IOSurfaceCreate((__bridge CFDictionaryRef)props);
    if (!surf) return -10;

    // Fill IOSurface with a deterministic gradient + checkerboard pattern so MetalFX runs on real edges.
    IOSurfaceLock(surf, 0, NULL);
    uint8_t *base = (uint8_t *)IOSurfaceGetBaseAddress(surf);
    size_t bpr = IOSurfaceGetBytesPerRow(surf);
    for (NSUInteger y = 0; y < inH; y++) {
        uint8_t *row = base + y * bpr;
        for (NSUInteger x = 0; x < inW; x++) {
            BOOL checker = (((x / 32) + (y / 32)) & 1) != 0;
            row[x * 4 + 0] = checker ? 220 : 40;  // B
            row[x * 4 + 1] = (uint8_t)((y * 255) / inH); // G
            row[x * 4 + 2] = checker ? 60 : 210;  // R
            row[x * 4 + 3] = 255;                 // A
        }
    }
    IOSurfaceUnlock(surf, 0, NULL);

    MTLTextureDescriptor *srcDesc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                           width:inW
                                                          height:inH
                                                       mipmapped:NO];
    srcDesc.usage = MTLTextureUsageShaderRead;
    srcDesc.storageMode = MTLStorageModeShared;
    id<MTLTexture> srcTex = [dev newTextureWithDescriptor:srcDesc iosurface:surf plane:0];
    CFRelease(surf);
    if (!srcTex) return -11;

    // 1:1 and downscale must cleanly return nil (bypass).
    if ([cache acquireForInputTexture:srcTex format:GH_FMT_BGRA8 outputWidth:inW outputHeight:inH] != nil)
        return -12;
    if ([cache acquireForInputTexture:srcTex format:GH_FMT_BGRA8 outputWidth:640 outputHeight:360] != nil)
        return -13;

    // Pool exhaustion test: 3 leases succeed, 4th returns nil until one is released.
    GHMetalFXLease *l0 = [cache acquireForInputTexture:srcTex format:GH_FMT_BGRA8 outputWidth:outW outputHeight:outH];
    GHMetalFXLease *l1 = [cache acquireForInputTexture:srcTex format:GH_FMT_BGRA8 outputWidth:outW outputHeight:outH];
    GHMetalFXLease *l2 = [cache acquireForInputTexture:srcTex format:GH_FMT_BGRA8 outputWidth:outW outputHeight:outH];
    GHMetalFXLease *l3 = [cache acquireForInputTexture:srcTex format:GH_FMT_BGRA8 outputWidth:outW outputHeight:outH];
    if (!l0 || !l1 || !l2 || l3 != nil) return -14;
    if (l0.output.storageMode != MTLStorageModePrivate) return -15;
    [cache releaseLease:l1];
    [cache releaseLease:l2];

    // Execute real GPU MetalFX spatial upscale and read back a small crop via blit only in test.
    MTLTextureDescriptor *readDesc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                           width:64
                                                          height:64
                                                       mipmapped:NO];
    readDesc.storageMode = MTLStorageModeShared;
    readDesc.usage = MTLTextureUsageShaderRead;
    id<MTLTexture> readback = [dev newTextureWithDescriptor:readDesc];
    if (!readback) {
        [cache releaseLease:l0];
        return -16;
    }

    id<MTLCommandBuffer> cmd = [queue commandBuffer];
    if (!cmd) {
        [cache releaseLease:l0];
        return -17;
    }
    if (l0.needsStagingCopy) {
        id<MTLBlitCommandEncoder> blitIn = [cmd blitCommandEncoder];
        [blitIn copyFromTexture:srcTex
                    sourceSlice:0
                    sourceLevel:0
                   sourceOrigin:MTLOriginMake(0, 0, 0)
                     sourceSize:MTLSizeMake(inW, inH, 1)
                      toTexture:l0.stagingInput
               destinationSlice:0
               destinationLevel:0
              destinationOrigin:MTLOriginMake(0, 0, 0)];
        [blitIn endEncoding];
    }
    [l0 encodeUpscaleWithSource:srcTex commandBuffer:cmd];
    id<MTLBlitCommandEncoder> blitOut = [cmd blitCommandEncoder];
    [blitOut copyFromTexture:l0.output
                 sourceSlice:0
                 sourceLevel:0
                sourceOrigin:MTLOriginMake(outW / 2 - 32, outH / 2 - 32, 0)
                  sourceSize:MTLSizeMake(64, 64, 1)
                   toTexture:readback
            destinationSlice:0
            destinationLevel:0
           destinationOrigin:MTLOriginMake(0, 0, 0)];
    [blitOut endEncoding];
    [cmd addCompletedHandler:^(id<MTLCommandBuffer> cb) {
        (void)cb;
        [cache releaseLease:l0];
    }];
    [cmd commit];
    [cmd waitUntilCompleted];
    if (cmd.status != MTLCommandBufferStatusCompleted || cmd.error != nil) return -18;

    uint8_t px[64 * 64 * 4];
    memset(px, 0, sizeof(px));
    [readback getBytes:px bytesPerRow:64 * 4 fromRegion:MTLRegionMake2D(0, 0, 64, 64) mipmapLevel:0];
    NSUInteger nonZero = 0;
    for (NSUInteger i = 0; i < 64 * 64; i++) {
        if (px[i * 4 + 0] > 10 || px[i * 4 + 1] > 10 || px[i * 4 + 2] > 10) nonZero++;
    }
    if (nonZero < 64 * 64 / 2) return -19;
    return 0;
}

static int test_upscale_hdr_and_pq10(id<MTLDevice> dev, id<MTLCommandQueue> queue, GHMetalFXCache *cache) {
    const NSUInteger inW = 640, inH = 360;
    const NSUInteger outW = 1280, outH = 720;

    // Extended linear HDR (RGBA16Float)
    MTLTextureDescriptor *hdrDesc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float
                                                           width:inW
                                                          height:inH
                                                       mipmapped:NO];
    hdrDesc.storageMode = MTLStorageModePrivate;
    hdrDesc.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget;
    id<MTLTexture> hdrTex = [dev newTextureWithDescriptor:hdrDesc];
    if (!hdrTex) return -20;

    GHMetalFXLease *hdrLease =
        [cache acquireForInputTexture:hdrTex format:GH_FMT_RGHA16F outputWidth:outW outputHeight:outH];
    if (!hdrLease) return -21;

    id<MTLCommandBuffer> hdrCmd = [queue commandBuffer];
    MTLRenderPassDescriptor *clearPass = [MTLRenderPassDescriptor renderPassDescriptor];
    clearPass.colorAttachments[0].texture = hdrTex;
    clearPass.colorAttachments[0].loadAction = MTLLoadActionClear;
    clearPass.colorAttachments[0].clearColor = MTLClearColorMake(1.5, 0.75, 0.25, 1.0);
    clearPass.colorAttachments[0].storeAction = MTLStoreActionStore;
    id<MTLRenderCommandEncoder> clr = [hdrCmd renderCommandEncoderWithDescriptor:clearPass];
    [clr endEncoding];
    [hdrLease encodeUpscaleWithSource:hdrTex commandBuffer:hdrCmd];
    [hdrCmd addCompletedHandler:^(id<MTLCommandBuffer> cb) {
        (void)cb;
        [cache releaseLease:hdrLease];
    }];
    [hdrCmd commit];
    [hdrCmd waitUntilCompleted];
    if (hdrCmd.status != MTLCommandBufferStatusCompleted || hdrCmd.error != nil) return -22;

    // PQ10 (BGR10A2Unorm input -> RGBA16Float staging + MetalFX)
    MTLTextureDescriptor *pqDesc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGR10A2Unorm
                                                           width:inW
                                                          height:inH
                                                       mipmapped:NO];
    pqDesc.storageMode = MTLStorageModePrivate;
    pqDesc.usage = MTLTextureUsageShaderRead;
    id<MTLTexture> pqTex = [dev newTextureWithDescriptor:pqDesc];
    if (!pqTex) return -23;

    GHMetalFXLease *pqLease =
        [cache acquireForInputTexture:pqTex format:GH_FMT_PQ10 outputWidth:outW outputHeight:outH];
    if (!pqLease || !pqLease.needsStagingCopy || !pqLease.stagingInput) return -24;

    id<MTLCommandBuffer> pqCmd = [queue commandBuffer];
    MTLRenderPassDescriptor *stagePass = [MTLRenderPassDescriptor renderPassDescriptor];
    stagePass.colorAttachments[0].texture = pqLease.stagingInput;
    stagePass.colorAttachments[0].loadAction = MTLLoadActionClear;
    stagePass.colorAttachments[0].clearColor = MTLClearColorMake(0.5, 0.5, 0.5, 1.0);
    stagePass.colorAttachments[0].storeAction = MTLStoreActionStore;
    id<MTLRenderCommandEncoder> stEnc = [pqCmd renderCommandEncoderWithDescriptor:stagePass];
    [stEnc endEncoding];
    [pqLease encodeUpscaleWithSource:pqTex commandBuffer:pqCmd];
    [pqCmd addCompletedHandler:^(id<MTLCommandBuffer> cb) {
        (void)cb;
        [cache releaseLease:pqLease];
    }];
    [pqCmd commit];
    [pqCmd waitUntilCompleted];
    if (pqCmd.status != MTLCommandBufferStatusCompleted || pqCmd.error != nil) return -25;
    return 0;
}

int gh_screen_test_metalfx(void) {
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        if (!dev || ![GHMetalFXCache supportedOnDevice:dev]) return 0;
        id<MTLCommandQueue> queue = [dev newCommandQueue];
        GHMetalFXCache *cache = [[GHMetalFXCache alloc] initWithDevice:dev];
        if (!queue || !cache) return -1;

        int rc = test_upscale_bgra_iosurface(dev, queue, cache);
        if (rc != 0) return rc;
        rc = test_upscale_hdr_and_pq10(dev, queue, cache);
        if (rc != 0) return rc;
        [cache reset];
        return 0;
    }
}
