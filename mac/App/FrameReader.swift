// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
@preconcurrency import IOSurface

/// A reader of one publisher's frames over the rmframes channel (`rmframes_sub.c`). Callbacks
/// arrive on the serial `queue` passed at init. Each frame's slot stays ours until `release`.
nonisolated final class FrameReader: @unchecked Sendable {
    struct Slots: @unchecked Sendable {
        let generation: UInt32
        let width: Int
        let height: Int
        let surfaces: [IOSurfaceRef]
    }

    var onSlots: (Slots) -> Void = { _ in }
    var onFrame: (rmf_frame_msg) -> Void = { _ in }
    var onCursorGlyph: (GuestCursorGlyph) -> Void = { _ in }
    var onCursorState: (GuestCursorState) -> Void = { _ in }
    var onGone: () -> Void = {}
    /// The publisher has as many readers as it serves and turned this one away. Nothing more
    /// comes; close and try again later.
    var onRefused: (String) -> Void = { _ in }

    private let queue: DispatchQueue
    private let subLock = NSLock()
    private var sub: OpaquePointer?
    /// Keeps this object alive for the C side until `close`.
    private var retained: Unmanaged<FrameReader>?

    init(queue: DispatchQueue = DispatchQueue(label: "com.ruxn.guesthouse.frames", qos: .userInteractive)) {
        self.queue = queue
    }

    /// Looks up `service` and says hello. Returns why it could not, such as no publisher by
    /// that name yet. Must be called on `queue`.
    func open(service: String, gpuSync: Bool = false) -> String? {
        close()
        let me = Unmanaged.passRetained(self)
        var callbacks = rmf_sub_callbacks()
        callbacks.ctx = me.toOpaque()
        callbacks.on_slots = { ctx, generation, width, height, count, surfaces in
            let reader = Unmanaged<FrameReader>.fromOpaque(ctx!).takeUnretainedValue()
            let list = (0..<Int(count)).compactMap { surfaces?[$0]?.takeUnretainedValue() }
            reader.delivered(Slots(generation: generation, width: Int(width), height: Int(height), surfaces: list))
        }
        callbacks.on_frame = { ctx, frame in
            let reader = Unmanaged<FrameReader>.fromOpaque(ctx!).takeUnretainedValue()
            if let frame, reader.sub != nil { reader.onFrame(frame.pointee) }
        }
        callbacks.on_gone = { ctx in
            let reader = Unmanaged<FrameReader>.fromOpaque(ctx!).takeUnretainedValue()
            if reader.sub != nil { reader.onGone() }
        }
        callbacks.on_refused = { ctx, reason in
            let text = reason.map { String(cString: $0) } ?? ""
            let reader = Unmanaged<FrameReader>.fromOpaque(ctx!).takeUnretainedValue()
            if reader.sub != nil { reader.onRefused(text) }
        }
        var cursorCallbacks = rmf_cursor_callbacks()
        cursorCallbacks.ctx = me.toOpaque()
        cursorCallbacks.on_cursor_glyph = { ctx, width, height, hotX, hotY, pixels, byteCount in
            let reader = Unmanaged<FrameReader>.fromOpaque(ctx!).takeUnretainedValue()
            guard reader.sub != nil, let pixels, byteCount > 0 else { return }
            let glyph = GuestCursorGlyph(
                width: Int(width),
                height: Int(height),
                hotX: Int(hotX),
                hotY: Int(hotY),
                bgra: Data(bytes: pixels, count: Int(byteCount))
            )
            reader.onCursorGlyph(glyph)
        }
        cursorCallbacks.on_cursor_state = { ctx, x, y, shown in
            let reader = Unmanaged<FrameReader>.fromOpaque(ctx!).takeUnretainedValue()
            if reader.sub != nil {
                reader.onCursorState(GuestCursorState(x: x, y: y, shown: shown))
            }
        }
        var error = [CChar](repeating: 0, count: 256)
        let flags = gpuSync ? UInt32(RMF_HELLO_GPU_SYNC) : 0
        guard let opened = rmf_sub_open_cursor(service, queue, callbacks, cursorCallbacks, flags, &error, error.count) else {
            me.release()
            return String(decoding: error.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
        }
        subLock.lock()
        sub = opened
        subLock.unlock()
        retained = me
        return nil
    }

    func release(generation: UInt32, slot: UInt32) {
        subLock.lock()
        if let sub {
            rmf_sub_release(sub, generation, slot)
        }
        subLock.unlock()
    }

    /// Says bye. Never call it from inside one of the callbacks: the C side may still be
    /// reading messages there, so hop to the next turn of `queue` first.
    func close() {
        subLock.lock()
        let current = sub
        self.sub = nil
        if let current {
            rmf_sub_close(current)
        }
        subLock.unlock()
        guard current != nil else { return }
        // The C side stops calling us once closed; let go of the reference it held on the
        // next turn, after any callback already under way has returned.
        if let retained {
            self.retained = nil
            queue.async { retained.release() }
        }
    }

    private func delivered(_ slots: Slots) {
        if sub != nil { onSlots(slots) }
    }
}
