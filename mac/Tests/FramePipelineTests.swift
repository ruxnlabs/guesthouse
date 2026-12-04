// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
@preconcurrency import IOSurface
@preconcurrency import Metal
import MachO
@preconcurrency import QuartzCore
import Testing

@objc private protocol TestSharedEventBroker {
    func relayEvent(_ handle: MTLSharedEventHandle, reply: @escaping @Sendable (MTLSharedEventHandle) -> Void)
}

private final class TestBrokerImpl: NSObject, TestSharedEventBroker, NSXPCListenerDelegate, @unchecked Sendable {
    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection connection: NSXPCConnection) -> Bool {
        let iface = NSXPCInterface(with: TestSharedEventBroker.self)
        iface.setClasses(NSSet(array: [MTLSharedEventHandle.self]) as! Set<AnyHashable>,
                         for: #selector(TestSharedEventBroker.relayEvent(_:reply:)),
                         argumentIndex: 0,
                         ofReply: false)
        iface.setClasses(NSSet(array: [MTLSharedEventHandle.self]) as! Set<AnyHashable>,
                         for: #selector(TestSharedEventBroker.relayEvent(_:reply:)),
                         argumentIndex: 0,
                         ofReply: true)
        connection.exportedInterface = iface
        connection.exportedObject = self
        connection.resume()
        return true
    }

    func relayEvent(_ handle: MTLSharedEventHandle, reply: @escaping @Sendable (MTLSharedEventHandle) -> Void) {
        reply(handle)
    }
}

struct FramePipelineTests {
    private func token(_ slot: UInt32, gen: UInt32 = 1) -> FrameSlotToken {
        FrameSlotToken(generation: gen, slot: slot, width: 1920, height: 1080)
    }

    @Test func immediateModePresentsWithoutSkippingAndCapsHeldAtTwo() {
        var ring = FrameSlotRing()

        let first = ring.arrived(token(0), immediate: true)
        #expect(first.present == token(0))
        #expect(first.release.isEmpty)
        #expect(!first.skipped)
        #expect(ring.heldCount == 1)

        let second = ring.arrived(token(1), immediate: true)
        #expect(second.present == token(1))
        #expect(second.release.isEmpty)
        #expect(!second.skipped)
        #expect(ring.heldCount == 2)

        // Rapid third frame releases the older leaving slot immediately without skipping.
        let third = ring.arrived(token(2), immediate: true)
        #expect(third.present == token(2))
        #expect(third.release == [token(0)])
        #expect(!third.skipped)
        #expect(ring.heldCount == 2)
        #expect(ring.shown == token(2))
        #expect(ring.leaving == token(1))

        // Display refresh releases the remaining leaving slot down to 1 held.
        #expect(ring.releaseLeaving() == token(1))
        #expect(ring.releaseLeaving() == nil)
        #expect(ring.heldCount == 1)
    }

    @Test func idleModeReplacesWaitingAndDrainsCleanly() {
        var ring = FrameSlotRing()

        let a = ring.arrived(token(0), immediate: false)
        #expect(a.present == nil)
        #expect(a.release.isEmpty)
        #expect(!a.skipped)

        let b = ring.arrived(token(1), immediate: false)
        #expect(b.present == nil)
        #expect(b.release == [token(0)])
        #expect(b.skipped)

        let ref = ring.refresh()
        #expect(ref.present == token(1))
        #expect(ref.release.isEmpty)
        #expect(ring.heldCount == 1)

        #expect(ring.drainAll() == [token(1)])
        #expect(ring.heldCount == 0)
    }

    @Test func newGenerationClearsWithoutReleasingOldGeneration() {
        var ring = FrameSlotRing()
        _ = ring.arrived(token(0, gen: 1), immediate: true)
        _ = ring.arrived(token(1, gen: 1), immediate: true)
        #expect(ring.heldCount == 2)

        ring.resetForNewGeneration()
        #expect(ring.heldCount == 0)
        #expect(ring.drainAll().isEmpty)
    }

    @Test func commitLatencyFormatsPercentiles() {
        var stats = CommitLatencyStats()
        #expect(stats.takeSummary() == nil)
        stats.record(hostTime: 1000, committedAt: 1000)
        let summary = stats.takeSummary()
        #expect(summary == "commit p50 0us p95 0us max 0us")
        #expect(stats.takeSummary() == nil)
    }

    @Test func aspectFitViewportCentersAndClampsZero() {
        #expect(
            AspectViewport.fit(pictureWidth: 1920, pictureHeight: 1080, drawableWidth: 1920, drawableHeight: 1080)
                == AspectViewport(originX: 0, originY: 0, width: 1920, height: 1080)
        )
        #expect(
            AspectViewport.fit(pictureWidth: 1920, pictureHeight: 1080, drawableWidth: 1920, drawableHeight: 1200)
                == AspectViewport(originX: 0, originY: 60, width: 1920, height: 1080)
        )
        #expect(
            AspectViewport.fit(pictureWidth: 1920, pictureHeight: 1080, drawableWidth: 2560, drawableHeight: 1080)
                == AspectViewport(originX: 320, originY: 0, width: 1920, height: 1080)
        )
        #expect(
            AspectViewport.fit(pictureWidth: 0, pictureHeight: 1080, drawableWidth: 800, drawableHeight: 600)
                == AspectViewport(originX: 0, originY: 0, width: 800, height: 600)
        )
    }

    @Test func presentLatencyFormatsPercentilesAndSkips() {
        var stats = PresentLatencyStats()
        #expect(stats.takeSummary() == nil)

        let nowTicks = mach_absolute_time()
        let startSec = PresentLatencyStats.hostTicksToMediaTimeSeconds(nowTicks)!
        stats.record(hostTime: nowTicks, presentedTime: startSec + 0.002)
        stats.record(hostTime: nowTicks, presentedTime: 0)
        let summary = stats.takeSummary()
        #expect(summary == "present p50 2000us p95 2000us max 2000us comp_skipped 1")
        #expect(stats.takeSummary() == nil)
    }

    @Test func gpuSlotTrackerDefersUntilGpuReadCompletesAndHandlesRedraws() {
        var tracker = GpuSlotTracker()

        // Frame 0 starts on GPU.
        #expect(tracker.presentStarted(token(0)).isEmpty)
        #expect(tracker.heldCount == 1)

        // Frame 1 starts before Frame 0 finishes on GPU: Frame 0 stays held.
        #expect(tracker.presentStarted(token(1)).isEmpty)
        #expect(tracker.heldCount == 2)

        // Frame 0 finishes on GPU and is no longer shown -> released at once.
        #expect(tracker.gpuCompleted(token(0)) == token(0))
        #expect(tracker.heldCount == 1)

        // Frame 1 finishes while still shown -> stays held for resize redraws.
        #expect(tracker.gpuCompleted(token(1)) == nil)
        #expect(tracker.heldCount == 1)

        // Resize redraw adds an in-flight read on Frame 1; Frame 2 starts before redraw completes.
        tracker.redrawStarted(token(1))
        #expect(tracker.presentStarted(token(2)).isEmpty)
        #expect(tracker.gpuCompleted(token(1)) == token(1))
        #expect(tracker.heldCount == 1)

        // Frame 2 finishes then Frame 3 arrives -> Frame 2 releases immediately on arrival.
        #expect(tracker.gpuCompleted(token(2)) == nil)
        #expect(tracker.presentStarted(token(3)) == [token(2)])
        #expect(tracker.drainAll() == [token(3)])
        #expect(tracker.heldCount == 0)
    }

    @Test func mailboxCoalescesAndGpuTrackerHandlesEarlyCompletion() {
        var mailbox = MetalPresentMailbox()

        let f0 = PendingMetalFrame(token: token(0), hostTime: 10, signalValue: 1)
        let f1 = PendingMetalFrame(token: token(1), hostTime: 20, signalValue: 2)
        let f2 = PendingMetalFrame(token: token(2), hostTime: 30, signalValue: 3)

        let e0 = mailbox.enqueue(f0)
        #expect(e0.superseded == nil)
        #expect(e0.shouldStartDrain)

        // Enqueuing before takeNext drains supersedes f0 immediately without starting a second drain.
        let e1 = mailbox.enqueue(f1)
        #expect(e1.superseded == token(0))
        #expect(!e1.shouldStartDrain)

        #expect(mailbox.takeNext() == f1)
        #expect(!mailbox.hasPending)

        // While draining f1, f2 queues up.
        let e2 = mailbox.enqueue(f2)
        #expect(e2.superseded == nil)
        #expect(!e2.shouldStartDrain)
        #expect(mailbox.takeNext() == f2)
        #expect(mailbox.takeNext() == nil)
        #expect(!mailbox.draining)

        // Early GPU completion (before finishPresenting sets shown) must keep token(1) held until finishPresenting.
        var tracker = GpuSlotTracker()
        tracker.beginPresenting(token(1))
        tracker.addGpuRead(token(1))
        #expect(tracker.finishGpuRead(token(1)) == nil)
        #expect(tracker.finishPresenting(token(1), succeeded: true).isEmpty)
        #expect(tracker.shown == token(1))
        #expect(tracker.heldCount == 1)

        // Failed presentation releases the unused slot if not currently shown.
        tracker.beginPresenting(token(2))
        tracker.addGpuRead(token(2))
        #expect(tracker.finishGpuRead(token(2)) == nil)
        #expect(tracker.finishPresenting(token(2), succeeded: false) == [token(2)])
        #expect(tracker.shown == token(1))
    }

    @Test func metalPresenterAndSharedEventXPCRoundTrip() async throws {
        guard let device = MTLCreateSystemDefaultDevice(),
              let presenter = MetalScreenPresenter(device: device),
              let producerQueue = device.makeCommandQueue(),
              let consumerQueue = device.makeCommandQueue()
        else { return }

        let surfaceProps: [CFString: Any] = [
            kIOSurfaceWidth: 64,
            kIOSurfaceHeight: 64,
            kIOSurfaceBytesPerElement: 4,
            kIOSurfaceBytesPerRow: 256,
            kIOSurfaceAllocSize: 64 * 256,
            kIOSurfacePixelFormat: 0x42475241 as UInt32,
        ]
        let surface = try #require(IOSurfaceCreate(surfaceProps as CFDictionary))
        presenter.updateSlots(generation: 1, width: 64, height: 64, surfaces: [surface])

        let layer = CAMetalLayer()
        MetalScreenPresenter.configure(layer: layer, device: device)
        #expect(layer.framebufferOnly)
        #expect(layer.isOpaque)
        #expect(!layer.displaySyncEnabled)
        #expect(layer.pixelFormat == .bgra8Unorm)

        let event = try #require(device.makeSharedEvent())
        let listener = NSXPCListener.anonymous()
        let delegate = TestBrokerImpl()
        listener.delegate = delegate
        listener.resume()

        let conn = NSXPCConnection(listenerEndpoint: listener.endpoint)
        let iface = NSXPCInterface(with: TestSharedEventBroker.self)
        iface.setClasses(NSSet(array: [MTLSharedEventHandle.self]) as! Set<AnyHashable>,
                         for: #selector(TestSharedEventBroker.relayEvent(_:reply:)),
                         argumentIndex: 0,
                         ofReply: false)
        iface.setClasses(NSSet(array: [MTLSharedEventHandle.self]) as! Set<AnyHashable>,
                         for: #selector(TestSharedEventBroker.relayEvent(_:reply:)),
                         argumentIndex: 0,
                         ofReply: true)
        conn.remoteObjectInterface = iface
        conn.resume()
        defer {
            conn.invalidate()
            listener.invalidate()
        }

        let proxy = try #require(conn.remoteObjectProxy as? TestSharedEventBroker)
        let handle = try #require(event.makeSharedEventHandle())
        let echoedHandle: MTLSharedEventHandle = await withCheckedContinuation { cont in
            proxy.relayEvent(handle) { cont.resume(returning: $0) }
        }
        let importedEvent = try #require(device.makeSharedEvent(handle: echoedHandle))

        let waitCmd = try #require(consumerQueue.makeCommandBuffer())
        waitCmd.encodeWaitForEvent(importedEvent, value: 1)

        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            waitCmd.addCompletedHandler { _ in cont.resume() }
            waitCmd.commit()

            if let sigCmd = producerQueue.makeCommandBuffer() {
                sigCmd.encodeSignalEvent(event, value: 1)
                sigCmd.commit()
            }
        }
        #expect(waitCmd.status == .completed)
    }

    @Test func hdrRghaSurfaceConfiguresExtendedLinearEdrLayer() throws {
        guard let device = MTLCreateSystemDefaultDevice(),
              let presenter = MetalScreenPresenter(device: device)
        else { return }

        let surfaceProps: [CFString: Any] = [
            kIOSurfaceWidth: 32,
            kIOSurfaceHeight: 32,
            kIOSurfaceBytesPerElement: 8,
            kIOSurfaceBytesPerRow: 32 * 8,
            kIOSurfaceAllocSize: 32 * 32 * 8,
            kIOSurfacePixelFormat: 0x5247_6841 as UInt32,
        ]
        let surface = try #require(IOSurfaceCreate(surfaceProps as CFDictionary))
        if let cs = CGColorSpace(name: CGColorSpace.extendedLinearSRGB) {
            IOSurfaceSetValue(surface, kIOSurfaceColorSpace, cs)
        }
        #expect(MetalSurfaceFormat.detect(from: surface) == .hdrExtendedLinear16F)

        let detected = presenter.updateSlots(generation: 2, width: 32, height: 32, surfaces: [surface])
        #expect(detected == .hdrExtendedLinear16F)

        let layer = CAMetalLayer()
        MetalScreenPresenter.configure(layer: layer, device: device, format: detected)
        #expect(layer.pixelFormat == .rgba16Float)
        #expect(layer.wantsExtendedDynamicRangeContent)
        #expect(layer.colorspace?.name == CGColorSpace.extendedLinearSRGB)

        MetalScreenPresenter.applyColorFormat(.sdrBGRA8, to: layer)
        #expect(layer.pixelFormat == .bgra8Unorm)
        #expect(!layer.wantsExtendedDynamicRangeContent)
    }

    @Test func idleRingAndGpuTrackerHandoffPreservesLatestShownSlot() {
        var ring = FrameSlotRing()
        _ = ring.arrived(token(0), immediate: false)
        _ = ring.refresh() // token(0) is now shown
        _ = ring.arrived(token(1), immediate: false) // token(1) is waiting

        // takeLatest picks waiting over shown and returns older slots for release.
        let latest = ring.takeLatest()
        #expect(latest.latest == token(1))
        #expect(latest.release == [token(0)])
        #expect(ring.heldCount == 0)

        // When waiting is nil, takeLatest falls back to shown.
        _ = ring.arrived(token(2), immediate: false)
        _ = ring.refresh()
        let fromShown = ring.takeLatest()
        #expect(fromShown.latest == token(2))
        #expect(fromShown.release.isEmpty)
        #expect(ring.heldCount == 0)

        // Metal adopts latest slot for immediate open-screen redraws.
        var tracker = GpuSlotTracker()
        #expect(tracker.adoptShown(token(1)).isEmpty)
        #expect(tracker.shown == token(1))
        #expect(tracker.adoptShown(token(2)) == [token(1)])
        #expect(tracker.shown == token(2))

        // While token(3) is reading in-flight alongside shown token(2), closing the Metal window
        // preserves token(2) for Overview without double-releasing it on late GPU completion.
        tracker.addGpuRead(token(2))
        tracker.addGpuRead(token(3))
        let preserved = tracker.drainAllPreservingShown()
        #expect(preserved.shown == token(2))
        #expect(preserved.release == [token(3)])
        #expect(tracker.heldCount == 0)
        #expect(tracker.finishGpuRead(token(2)) == nil)

        // Overview adopts preserved token and releases previous ring slots cleanly.
        _ = ring.arrived(token(0), immediate: false)
        #expect(ring.adoptShown(token(2)) == [token(0)])
        #expect(ring.shown == token(2))
        #expect(ring.heldCount == 1)
    }
}
