// SPDX-License-Identifier: GPL-2.0-or-later
import CoreGraphics
import Foundation
@preconcurrency import IOSurface
@preconcurrency import Metal
@preconcurrency import QuartzCore

/// Surface pixel formats supported for zero-copy Metal presentation.
nonisolated enum MetalSurfaceFormat: Equatable, Sendable {
    case sdrBGRA8
    case hdrPQ10
    case hdrExtendedLinear16F

    var isHDR: Bool { self != .sdrBGRA8 }

    var surfacePixelFormat: MTLPixelFormat {
        switch self {
        case .sdrBGRA8: .bgra8Unorm
        case .hdrPQ10: .bgr10a2Unorm
        case .hdrExtendedLinear16F: .rgba16Float
        }
    }

    static func detect(from surface: IOSurfaceRef) -> MetalSurfaceFormat {
        switch IOSurfaceGetPixelFormat(surface) {
        case 0x5247_6841: // 'RGhA' (64RGBAHalf)
            return .hdrExtendedLinear16F
        case 0x6c31_3072: // 'l10r' (ARGB2101010LEPacked)
            return .hdrPQ10
        default:
            return .sdrBGRA8
        }
    }
}

/// Presents `IOSurface`-backed slot textures into `CAMetalLayer` drawables without AppKit
/// backing-store copies, enabling fullscreen Direct-to-Display scanout, GPU-to-GPU shared event
/// synchronization, and real `addPresentedHandler:` telemetry.
nonisolated final class MetalScreenPresenter: @unchecked Sendable {
    let device: MTLDevice
    private let queue: MTLCommandQueue
    private let sampler: MTLSamplerState
    private let sdrPipeline: MTLRenderPipelineState
    private let hdrPipeline: MTLRenderPipelineState
    private let slotsLock = NSLock()
    private var slotTextures: [MTLTexture?] = []
    private var slotGeneration: UInt32 = 0

    private static let shaderSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct VertexOut {
        float4 position [[position]];
        float2 uv;
    };

    vertex VertexOut fullscreenVertex(uint vid [[vertex_id]]) {
        float2 pos[3] = {
            float2(-1.0, -1.0),
            float2( 3.0, -1.0),
            float2(-1.0,  3.0)
        };
        float2 uv[3] = {
            float2(0.0, 1.0),
            float2(2.0, 1.0),
            float2(0.0, -1.0)
        };
        VertexOut out;
        out.position = float4(pos[vid], 0.0, 1.0);
        out.uv = uv[vid];
        return out;
    }

    fragment half4 sampleSurface(VertexOut in [[stage_in]],
                                 texture2d<float> surfaceTex [[texture(0)]],
                                 sampler samp [[sampler(0)]]) {
        float4 color = surfaceTex.sample(samp, in.uv);
        return half4(half3(color.rgb), 1.0h);
    }
    """

    init?(device: MTLDevice) {
        guard let queue = device.makeCommandQueue() else { return nil }
        let library: MTLLibrary
        do {
            library = try device.makeLibrary(source: Self.shaderSource, options: nil)
        } catch {
            return nil
        }
        guard let vertex = library.makeFunction(name: "fullscreenVertex"),
              let fragment = library.makeFunction(name: "sampleSurface")
        else { return nil }

        let samplerDesc = MTLSamplerDescriptor()
        samplerDesc.minFilter = .linear
        samplerDesc.magFilter = .linear
        samplerDesc.sAddressMode = .clampToEdge
        samplerDesc.tAddressMode = .clampToEdge
        guard let sampler = device.makeSamplerState(descriptor: samplerDesc) else { return nil }

        guard let sdr = Self.makePipeline(device: device, vertex: vertex, fragment: fragment, pixelFormat: .bgra8Unorm),
              let hdr = Self.makePipeline(device: device, vertex: vertex, fragment: fragment, pixelFormat: .rgba16Float)
        else { return nil }

        self.device = device
        self.queue = queue
        self.sampler = sampler
        self.sdrPipeline = sdr
        self.hdrPipeline = hdr
    }

    private static func makePipeline(
        device: MTLDevice,
        vertex: MTLFunction,
        fragment: MTLFunction,
        pixelFormat: MTLPixelFormat
    ) -> MTLRenderPipelineState? {
        let desc = MTLRenderPipelineDescriptor()
        desc.vertexFunction = vertex
        desc.fragmentFunction = fragment
        desc.colorAttachments[0].pixelFormat = pixelFormat
        return try? device.makeRenderPipelineState(descriptor: desc)
    }

    static func configure(layer: CAMetalLayer, device: MTLDevice, hdr: Bool = false) {
        configure(layer: layer, device: device, format: hdr ? .hdrPQ10 : .sdrBGRA8)
    }

    static func configure(layer: CAMetalLayer, device: MTLDevice, format: MetalSurfaceFormat) {
        layer.device = device
        layer.framebufferOnly = true
        layer.isOpaque = true
        layer.maximumDrawableCount = 3
        layer.presentsWithTransaction = false
        // WindowServer already composites windowed layers tear-free on VSync; `displaySyncEnabled`
        // creates a VSync-throttled 3-drawable FIFO that stalls `nextDrawable()` and adds ~3 frames
        // of latency under 120 Hz jitter or 240 Hz feeds.
        layer.displaySyncEnabled = false
        layer.allowsNextDrawableTimeout = true
        layer.backgroundColor = CGColor(red: 0, green: 0, blue: 0, alpha: 1)
        layer.actions = [
            "contents": NSNull(),
            "bounds": NSNull(),
            "position": NSNull(),
            "drawableSize": NSNull(),
        ]
        applyColorFormat(format, to: layer)
    }

    static func applyColorFormat(_ format: MetalSurfaceFormat, to layer: CAMetalLayer) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        switch format {
        case .sdrBGRA8:
            layer.pixelFormat = .bgra8Unorm
            layer.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
            layer.wantsExtendedDynamicRangeContent = false
        case .hdrExtendedLinear16F:
            layer.pixelFormat = .rgba16Float
            layer.colorspace = CGColorSpace(name: CGColorSpace.extendedLinearSRGB)
            layer.wantsExtendedDynamicRangeContent = true
        case .hdrPQ10:
            layer.pixelFormat = .rgba16Float
            layer.colorspace = CGColorSpace(name: CGColorSpace.itur_2100_PQ)
            layer.wantsExtendedDynamicRangeContent = true
        }
        CATransaction.commit()
    }

    @discardableResult
    func updateSlots(generation: UInt32, width: Int, height: Int, surfaces: [IOSurfaceRef]) -> MetalSurfaceFormat {
        let format = surfaces.first.map(MetalSurfaceFormat.detect) ?? .sdrBGRA8
        guard width > 0, height > 0 else {
            slotsLock.lock()
            slotGeneration = generation
            slotTextures = Array(repeating: nil, count: surfaces.count)
            slotsLock.unlock()
            return format
        }
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: format.surfacePixelFormat, width: width, height: height, mipmapped: false
        )
        desc.usage = .shaderRead
        desc.storageMode = .shared
        let textures = surfaces.map { surface in
            device.makeTexture(descriptor: desc, iosurface: surface, plane: 0)
        }
        slotsLock.lock()
        slotGeneration = generation
        slotTextures = textures
        slotsLock.unlock()
        return format
    }

    func clearSlots() {
        slotsLock.lock()
        slotTextures.removeAll()
        slotGeneration = 0
        slotsLock.unlock()
    }

    private func textureForSlot(_ slotIndex: Int, generation: UInt32) -> MTLTexture? {
        slotsLock.lock()
        defer { slotsLock.unlock() }
        guard generation == slotGeneration, slotIndex >= 0, slotIndex < slotTextures.count else {
            return nil
        }
        return slotTextures[slotIndex]
    }

    func clear(layer: CAMetalLayer) {
        autoreleasepool {
            guard layer.drawableSize.width >= 1, layer.drawableSize.height >= 1,
                  let drawable = layer.nextDrawable(),
                  let cmd = queue.makeCommandBuffer()
            else { return }
            let pass = MTLRenderPassDescriptor()
            pass.colorAttachments[0].texture = drawable.texture
            pass.colorAttachments[0].loadAction = .clear
            pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
            pass.colorAttachments[0].storeAction = .store
            if let encoder = cmd.makeRenderCommandEncoder(descriptor: pass) {
                encoder.endEncoding()
            }
            cmd.present(drawable)
            cmd.commit()
        }
    }

    func present(
        slotIndex: Int,
        generation: UInt32,
        to layer: CAMetalLayer,
        drawableSize: CGSize,
        waitEvent: MTLSharedEvent?,
        waitValue: UInt64,
        onCompleted: @escaping @Sendable () -> Void,
        onPresented: @escaping @Sendable (CFTimeInterval) -> Void
    ) -> Bool {
        autoreleasepool {
            guard let texture = textureForSlot(slotIndex, generation: generation),
                  drawableSize.width >= 1, drawableSize.height >= 1,
                  let drawable = layer.nextDrawable(),
                  let cmd = queue.makeCommandBuffer()
            else { return false }

            if let waitEvent, waitValue > 0 {
                cmd.encodeWaitForEvent(waitEvent, value: waitValue)
            }

            let dw = drawable.texture.width
            let dh = drawable.texture.height
            let fit = AspectViewport.fit(
                pictureWidth: texture.width,
                pictureHeight: texture.height,
                drawableWidth: dw,
                drawableHeight: dh
            )

            let pass = MTLRenderPassDescriptor()
            pass.colorAttachments[0].texture = drawable.texture
            pass.colorAttachments[0].loadAction = .clear
            pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
            pass.colorAttachments[0].storeAction = .store

            guard let encoder = cmd.makeRenderCommandEncoder(descriptor: pass) else { return false }
            let pipeline = layer.pixelFormat == .rgba16Float ? hdrPipeline : sdrPipeline
            encoder.setRenderPipelineState(pipeline)
            encoder.setViewport(MTLViewport(
                originX: fit.originX, originY: fit.originY,
                width: fit.width, height: fit.height,
                znear: 0, zfar: 1
            ))
            encoder.setFragmentTexture(texture, index: 0)
            encoder.setFragmentSamplerState(sampler, index: 0)
            encoder.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
            encoder.endEncoding()

            drawable.addPresentedHandler { presented in
                onPresented(presented.presentedTime)
            }
            cmd.addCompletedHandler { _ in
                onCompleted()
            }
            cmd.present(drawable)
            cmd.commit()
            return true
        }
    }
}
