// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
@preconcurrency import IOSurface
import MachO
@preconcurrency import Metal
import os
@preconcurrency import QuartzCore

nonisolated struct SurfaceBox: @unchecked Sendable {
    let surface: IOSurfaceRef?
}

nonisolated private final class MetalTarget: @unchecked Sendable {
    let layer: CAMetalLayer
    var drawableSize: CGSize

    init(layer: CAMetalLayer, drawableSize: CGSize) {
        self.layer = layer
        self.drawableSize = drawableSize
    }
}

nonisolated private final class LayerTarget: @unchecked Sendable {
    let layer: CALayer
    let wakeLeaving: @Sendable () -> Void

    init(layer: CALayer, wakeLeaving: @escaping @Sendable () -> Void) {
        self.layer = layer
        self.wakeLeaving = wakeLeaving
    }
}

/// Runs Mach frame reads, slot management, and `CAMetalLayer` / `CALayer` presentation on a
/// high-priority serial queue so frame delivery never waits on `DispatchQueue.main` or a polling
/// `CADisplayLink`.
nonisolated final class FrameEngine: @unchecked Sendable {
    struct SlowPresenter {
        var pace: PresenterPace
        let show: @MainActor @Sendable (SurfaceBox) -> Void
    }

    struct SecondStats: Sendable {
        let shown: Int
        let skipped: Int
        let received: Int
        let mostHeld: Int
        let latencySummary: String?
        let presentSummary: String?
        let size: (width: Int, height: Int)?
        let isShowing: Bool
    }

    let queue = DispatchQueue(label: "com.ruxn.guesthouse.frames", qos: .userInteractive)
    private let reader: FrameReader
    private let service: String
    private let machineName: String
    private let log: Logger
    private let fetchFrameSyncHandle: (@escaping @Sendable (MTLSharedEventHandle?) -> Void) -> Void
    private let metalPresenter: MetalScreenPresenter? = MTLCreateSystemDefaultDevice().flatMap {
        MetalScreenPresenter(device: $0)
    }

    private var slots: FrameReader.Slots?
    private var sharedEvent: MTLSharedEvent?
    private var attachToken: UInt64 = 0
    private var slotRing = FrameSlotRing()
    private var gpuSlots = GpuSlotTracker()
    private var metalTargets: [UUID: MetalTarget] = [:]
    private var layerTargets: [UUID: LayerTarget] = [:]
    private var slowPresenters: [UUID: SlowPresenter] = [:]

    private var running = false
    private var leavingWakeArmed = false
    private var reportedShowing = false
    private var reportedSize: (width: Int, height: Int)?
    private var attachWork: DispatchWorkItem?
    private var idleTimer: DispatchSourceTimer?

    private var shownCount = 0
    private var skippedCount = 0
    private var receivedCount = 0
    private var mostHeld = 0
    private var latency = CommitLatencyStats()
    private var presentLatency = PresentLatencyStats()

    private static let attachInterval: TimeInterval = 1
    private static let retryAfterRefusal: TimeInterval = 5

    var onShowingChanged: @MainActor @Sendable (ScreenSession.State) -> Void = { _ in }
    var onPictureSizeChanged: @MainActor @Sendable ((width: Int, height: Int)?) -> Void = { _ in }
    var onRefused: @MainActor @Sendable (String?) -> Void = { _ in }

    init(
        service: String,
        machineName: String,
        log: Logger,
        fetchFrameSyncHandle: @escaping (@escaping @Sendable (MTLSharedEventHandle?) -> Void) -> Void = { $0(nil) }
    ) {
        self.service = service
        self.machineName = machineName
        self.log = log
        self.fetchFrameSyncHandle = fetchFrameSyncHandle
        self.reader = FrameReader(queue: queue)
        reader.onSlots = { [unowned self] in newSlots($0) }
        reader.onFrame = { [unowned self] in arrived($0) }
        reader.onRefused = { [unowned self] reason in
            queue.async { self.publisherRefused(reason) }
        }
        reader.onGone = { [unowned self] in
            queue.async { self.publisherGone() }
        }
    }

    func addMetalWindowTarget(_ id: UUID, layer: CAMetalLayer, drawableSize: CGSize) {
        queue.async {
            if let presenter = self.metalPresenter {
                MetalScreenPresenter.configure(layer: layer, device: presenter.device)
            }
            let target = MetalTarget(layer: layer, drawableSize: drawableSize)
            self.metalTargets[id] = target
            if let token = self.gpuSlots.shown {
                self.redraw(token, on: target)
            }
            self.startIfNeeded()
            self.updateIdleTimer()
        }
    }

    func updateMetalDrawableSize(_ id: UUID, drawableSize: CGSize) {
        queue.async {
            guard let target = self.metalTargets[id] else { return }
            target.drawableSize = drawableSize
            if let token = self.gpuSlots.shown {
                self.redraw(token, on: target)
            }
        }
    }

    func addWindowTarget(_ id: UUID, layer: CALayer, wakeLeaving: @escaping @Sendable () -> Void) {
        queue.async {
            let target = LayerTarget(layer: layer, wakeLeaving: wakeLeaving)
            if let surface = self.currentShownSurface() {
                Self.commit(surface, to: [target])
            }
            self.layerTargets[id] = target
            self.startIfNeeded()
            self.updateIdleTimer()
        }
    }

    func removeWindowTarget(_ id: UUID) {
        queue.async {
            let removedMetal = self.metalTargets.removeValue(forKey: id) != nil
            let removedLayer = self.layerTargets.removeValue(forKey: id) != nil
            guard removedMetal || removedLayer else { return }
            if self.metalTargets.isEmpty {
                for old in self.gpuSlots.drainAll() {
                    self.reader.release(generation: old.generation, slot: old.slot)
                }
            }
            self.stopIfNoTargets()
        }
    }

    func addSlowPresenter(_ id: UUID, interval: TimeInterval, show: @escaping @MainActor @Sendable (SurfaceBox) -> Void) {
        queue.async {
            var presenter = SlowPresenter(pace: PresenterPace(interval: interval), show: show)
            if let surface = self.currentShownSurface() {
                presenter.pace.given(at: Date())
                let box = SurfaceBox(surface: surface)
                DispatchQueue.main.async { MainActor.assumeIsolated { show(box) } }
            }
            self.slowPresenters[id] = presenter
            self.startIfNeeded()
            self.updateIdleTimer()
        }
    }

    func removeSlowPresenter(_ id: UUID) {
        queue.async {
            guard self.slowPresenters.removeValue(forKey: id) != nil else { return }
            self.stopIfNoTargets()
        }
    }

    func releaseLeaving() {
        queue.async {
            self.leavingWakeArmed = false
            if let old = self.slotRing.releaseLeaving() {
                self.reader.release(generation: old.generation, slot: old.slot)
            }
        }
    }

    func snapshotSecondStats(completion: @escaping @Sendable (SecondStats) -> Void) {
        queue.async {
            let stats = SecondStats(
                shown: self.shownCount,
                skipped: self.skippedCount,
                received: self.receivedCount,
                mostHeld: self.mostHeld,
                latencySummary: self.latency.takeSummary(),
                presentSummary: self.presentLatency.takeSummary(),
                size: self.reportedSize,
                isShowing: self.reportedShowing
            )
            self.shownCount = 0
            self.skippedCount = 0
            self.receivedCount = 0
            self.mostHeld = self.currentHeldCount
            completion(stats)
        }
    }

    private var currentHeldCount: Int {
        gpuSlots.heldCount + slotRing.heldCount
    }

    private func currentShownSurface() -> IOSurfaceRef? {
        guard let shown = gpuSlots.shown ?? slotRing.shown,
              let slots,
              shown.generation == slots.generation,
              Int(shown.slot) < slots.surfaces.count
        else { return nil }
        return slots.surfaces[Int(shown.slot)]
    }

    private func startIfNeeded() {
        guard !running else { return }
        running = true
        attach()
    }

    private func stopIfNoTargets() {
        if metalTargets.isEmpty && layerTargets.isEmpty && slowPresenters.isEmpty {
            stop()
        } else {
            updateIdleTimer()
        }
    }

    private func stop() {
        guard running else { return }
        running = false
        idleTimer?.cancel()
        idleTimer = nil
        attachWork?.cancel()
        attachWork = nil
        detach()
        log.info("Screen of \(self.machineName, privacy: .public) detached")
    }

    private func updateIdleTimer() {
        idleTimer?.cancel()
        idleTimer = nil
        guard running, metalTargets.isEmpty, layerTargets.isEmpty,
              let interval = slowPresenters.values.map(\.pace.interval).min()
        else { return }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        let period = max(interval, 0.05)
        timer.schedule(deadline: .now() + period, repeating: period)
        timer.setEventHandler { [weak self] in self?.refreshIdle() }
        timer.resume()
        idleTimer = timer
    }

    private func attach() {
        guard running else { return }
        attachWork?.cancel()
        attachWork = nil
        attachToken &+= 1
        let token = attachToken
        if metalPresenter != nil, !service.isEmpty {
            fetchFrameSyncHandle { [weak self] handle in
                guard let self else { return }
                self.queue.async {
                    self.openReader(expectedToken: token, handle: handle)
                }
            }
        } else {
            openReader(expectedToken: token, handle: nil)
        }
    }

    private func openReader(expectedToken: UInt64, handle: MTLSharedEventHandle?) {
        guard running, attachToken == expectedToken else { return }
        sharedEvent = handle.flatMap { metalPresenter?.device.makeSharedEvent(handle: $0) }
        let gpuSync = sharedEvent != nil
        if let reason = reader.open(service: service, gpuSync: gpuSync) {
            sharedEvent = nil
            log.debug("No screen for \(self.machineName, privacy: .public) yet: \(reason, privacy: .public)")
            scheduleAttach(after: Self.attachInterval)
            return
        }
        log.info("Screen of \(self.machineName, privacy: .public) attached to \(self.service, privacy: .public) (gpuSync \(gpuSync))")
    }

    private func scheduleAttach(after seconds: TimeInterval) {
        let work = DispatchWorkItem { [weak self] in self?.attach() }
        attachWork = work
        queue.asyncAfter(deadline: .now() + seconds, execute: work)
    }

    private func detach() {
        attachToken &+= 1
        sharedEvent = nil
        for old in gpuSlots.drainAll() {
            reader.release(generation: old.generation, slot: old.slot)
        }
        for old in slotRing.drainAll() {
            reader.release(generation: old.generation, slot: old.slot)
        }
        leavingWakeArmed = false
        metalPresenter?.clearSlots()
        reader.close()
        slots = nil
        if let presenter = metalPresenter {
            for target in metalTargets.values {
                presenter.clear(layer: target.layer)
            }
        }
        Self.commit(nil, to: Array(layerTargets.values))
        deliverNothingToSlowPresenters()
        if reportedSize != nil {
            reportedSize = nil
            let notifySize = onPictureSizeChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notifySize(nil) } }
        }
        if reportedShowing {
            reportedShowing = false
            let notifyState = onShowingChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notifyState(.waiting) } }
        }
    }

    private func publisherRefused(_ reason: String) {
        guard running else { return }
        log.info("Screen of \(self.machineName, privacy: .public) refused: \(reason, privacy: .public)")
        gpuSlots.resetForNewGeneration()
        slotRing.resetForNewGeneration()
        detach()
        let msg = String(localized: "Four programs are already showing this machine's screen.")
        let notifyRefused = onRefused
        DispatchQueue.main.async { MainActor.assumeIsolated { notifyRefused(msg) } }
        scheduleAttach(after: Self.retryAfterRefusal)
    }

    private func publisherGone() {
        guard running else { return }
        log.info("Screen of \(self.machineName, privacy: .public): publisher went away")
        gpuSlots.resetForNewGeneration()
        slotRing.resetForNewGeneration()
        detach()
        attach()
    }

    private func newSlots(_ new: FrameReader.Slots) {
        gpuSlots.resetForNewGeneration()
        slotRing.resetForNewGeneration()
        leavingWakeArmed = false
        slots = new
        metalPresenter?.updateSlots(
            generation: new.generation,
            width: new.width,
            height: new.height,
            surfaces: new.surfaces
        )
        let notifyRefused = onRefused
        DispatchQueue.main.async { MainActor.assumeIsolated { notifyRefused(nil) } }
        log.info("Screen of \(self.machineName, privacy: .public): \(new.surfaces.count) slots of \(new.width)x\(new.height), generation \(new.generation)")
    }

    private func arrived(_ frame: rmf_frame_msg) {
        guard let slots, frame.generation == slots.generation else { return }
        guard Int(frame.slot) < slots.surfaces.count else {
            reader.release(generation: frame.generation, slot: frame.slot)
            return
        }
        receivedCount += 1
        let token = FrameSlotToken(
            generation: frame.generation, slot: frame.slot,
            width: Int(frame.width), height: Int(frame.height)
        )

        if let presenter = metalPresenter, !metalTargets.isEmpty {
            arrivedMetal(frame: frame, token: token, slots: slots, presenter: presenter)
            return
        }

        let hasWindow = !layerTargets.isEmpty
        let outcome = slotRing.arrived(token, immediate: hasWindow)

        if let present = outcome.present {
            let surface = slots.surfaces[Int(present.slot)]
            Self.commit(surface, to: Array(layerTargets.values))
            latency.record(hostTime: frame.host_time, committedAt: mach_absolute_time())
            shownCount += 1
            deliverToSlowPresenters(surface)
            updateReportedMetadata(width: present.width, height: present.height)
            if slotRing.hasLeaving, !leavingWakeArmed {
                leavingWakeArmed = true
                for target in layerTargets.values { target.wakeLeaving() }
            }
        } else if outcome.skipped {
            skippedCount += 1
        }

        for old in outcome.release {
            reader.release(generation: old.generation, slot: old.slot)
        }
        mostHeld = max(mostHeld, currentHeldCount)
    }

    private func arrivedMetal(
        frame: rmf_frame_msg,
        token: FrameSlotToken,
        slots: FrameReader.Slots,
        presenter: MetalScreenPresenter
    ) {
        var anyPresented = false
        for target in metalTargets.values {
            let ok = presenter.present(
                slotIndex: Int(token.slot),
                generation: token.generation,
                to: target.layer,
                drawableSize: target.drawableSize,
                waitEvent: sharedEvent,
                waitValue: frame.signal_value,
                onCompleted: { [weak self] in
                    self?.queue.async {
                        guard let self else { return }
                        if let release = self.gpuSlots.gpuCompleted(token) {
                            self.reader.release(generation: release.generation, slot: release.slot)
                        }
                    }
                },
                onPresented: { [weak self] presentedTime in
                    self?.queue.async {
                        self?.presentLatency.record(hostTime: frame.host_time, presentedTime: presentedTime)
                    }
                }
            )
            guard ok else { continue }
            if !anyPresented {
                anyPresented = true
                for old in gpuSlots.presentStarted(token) {
                    reader.release(generation: old.generation, slot: old.slot)
                }
            } else {
                gpuSlots.redrawStarted(token)
            }
        }

        let surface = slots.surfaces[Int(token.slot)]
        if !layerTargets.isEmpty {
            Self.commit(surface, to: Array(layerTargets.values))
        }

        if anyPresented {
            latency.record(hostTime: frame.host_time, committedAt: mach_absolute_time())
            shownCount += 1
            deliverToSlowPresenters(surface)
            updateReportedMetadata(width: token.width, height: token.height)
        } else {
            skippedCount += 1
            deliverToSlowPresenters(surface)
            updateReportedMetadata(width: token.width, height: token.height)
            reader.release(generation: token.generation, slot: token.slot)
        }
        mostHeld = max(mostHeld, currentHeldCount)
    }

    private func redraw(_ token: FrameSlotToken, on target: MetalTarget) {
        guard let presenter = metalPresenter else { return }
        let ok = presenter.present(
            slotIndex: Int(token.slot),
            generation: token.generation,
            to: target.layer,
            drawableSize: target.drawableSize,
            waitEvent: nil,
            waitValue: 0,
            onCompleted: { [weak self] in
                self?.queue.async {
                    guard let self else { return }
                    if let release = self.gpuSlots.gpuCompleted(token) {
                        self.reader.release(generation: release.generation, slot: release.slot)
                    }
                }
            },
            onPresented: { _ in }
        )
        if ok {
            gpuSlots.redrawStarted(token)
        }
    }

    private func refreshIdle() {
        let outcome = slotRing.refresh()
        for old in outcome.release {
            reader.release(generation: old.generation, slot: old.slot)
        }
        guard let present = outcome.present else {
            catchUpSlowPresenters()
            return
        }
        guard let slots, present.generation == slots.generation, Int(present.slot) < slots.surfaces.count else {
            return
        }
        let surface = slots.surfaces[Int(present.slot)]
        shownCount += 1
        deliverToSlowPresenters(surface)
        updateReportedMetadata(width: present.width, height: present.height)
        mostHeld = max(mostHeld, currentHeldCount)
    }

    private func updateReportedMetadata(width: Int, height: Int) {
        if reportedSize?.width != width || reportedSize?.height != height {
            reportedSize = (width, height)
            let size = (width: width, height: height)
            let notifySize = onPictureSizeChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notifySize(size) } }
        }
        if !reportedShowing {
            reportedShowing = true
            let notifyState = onShowingChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notifyState(.showing) } }
        }
    }

    private func deliverToSlowPresenters(_ surface: IOSurfaceRef?) {
        guard !slowPresenters.isEmpty else { return }
        let now = Date()
        for (id, var presenter) in slowPresenters {
            let given = presenter.pace.offered(at: now)
            slowPresenters[id] = presenter
            if given {
                let box = SurfaceBox(surface: surface)
                let show = presenter.show
                DispatchQueue.main.async { MainActor.assumeIsolated { show(box) } }
            }
        }
    }

    private func catchUpSlowPresenters() {
        guard !slowPresenters.isEmpty, let surface = currentShownSurface() else { return }
        let now = Date()
        for (id, var presenter) in slowPresenters where presenter.pace.due(at: now) {
            slowPresenters[id] = presenter
            let box = SurfaceBox(surface: surface)
            let show = presenter.show
            DispatchQueue.main.async { MainActor.assumeIsolated { show(box) } }
        }
    }

    private func deliverNothingToSlowPresenters() {
        guard !slowPresenters.isEmpty else { return }
        let now = Date()
        for (id, var presenter) in slowPresenters {
            presenter.pace.given(at: now)
            slowPresenters[id] = presenter
            let box = SurfaceBox(surface: nil)
            let show = presenter.show
            DispatchQueue.main.async { MainActor.assumeIsolated { show(box) } }
        }
    }

    private static func commit(_ surface: IOSurfaceRef?, to targets: [LayerTarget]) {
        guard !targets.isEmpty else { return }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        for target in targets {
            target.layer.contents = surface
        }
        CATransaction.commit()
        CATransaction.flush()
    }
}
