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

/// Runs Mach frame reads on `queue` and `CAMetalLayer` presentation on `presentQueue` via a
/// single-slot mailbox so `nextDrawable()` never blocks `rmframes` slot ingress or releases.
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
    private let presentQueue = DispatchQueue(label: "com.ruxn.guesthouse.present", qos: .userInteractive)
    private let presentLock = NSLock()
    private let reader: FrameReader
    private let service: String
    private let machineName: String
    private let log: Logger
    private let fetchFrameSyncHandle: (@escaping @Sendable (MTLSharedEventHandle?) -> Void) -> Void
    private let metalPresenter: MetalScreenPresenter? = MTLCreateSystemDefaultDevice().flatMap {
        MetalScreenPresenter(device: $0)
    }

    private var slots: FrameReader.Slots?
    private var slotRing = FrameSlotRing()
    private var gpuSlots = GpuSlotTracker()
    private var mailbox = MetalPresentMailbox()
    private var activeGeneration: UInt32 = 0
    private var currentSurfaceFormat: MetalSurfaceFormat = .sdrBGRA8
    private var sharedEvent: MTLSharedEvent?
    private var metalTargets: [UUID: MetalTarget] = [:]
    private var layerTargets: [UUID: LayerTarget] = [:]
    private var slowPresenters: [UUID: SlowPresenter] = [:]

    private var running = false
    private var attachToken: UInt64 = 0
    private var leavingWakeArmed = false
    private var reportedShowing = false
    private var reportedSize: (width: Int, height: Int)?
    private var reportedCursorGlyph: GuestCursorGlyph?
    private var reportedCursorShown: Bool?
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
    var onCursorGlyphChanged: @MainActor @Sendable (GuestCursorGlyph?) -> Void = { _ in }
    var onCursorShownChanged: @MainActor @Sendable (Bool) -> Void = { _ in }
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
        reader.onCursorGlyph = { [unowned self] glyph in
            guard self.reportedCursorGlyph != glyph else { return }
            self.reportedCursorGlyph = glyph
            let notify = self.onCursorGlyphChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notify(glyph) } }
        }
        reader.onCursorState = { [unowned self] state in
            guard self.reportedCursorShown != state.shown else { return }
            self.reportedCursorShown = state.shown
            let notify = self.onCursorShownChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notify(state.shown) } }
        }
        reader.onRefused = { [unowned self] reason in
            queue.async { self.publisherRefused(reason) }
        }
        reader.onGone = { [unowned self] in
            queue.async { self.publisherGone() }
        }
    }

    private func withPresentLock<T>(_ body: () -> T) -> T {
        presentLock.lock()
        defer { presentLock.unlock() }
        return body()
    }

    func addMetalWindowTarget(_ id: UUID, layer: CAMetalLayer, drawableSize: CGSize) {
        queue.async {
            let format = self.withPresentLock { self.currentSurfaceFormat }
            if let presenter = self.metalPresenter {
                MetalScreenPresenter.configure(layer: layer, device: presenter.device, format: format)
            }
            let target = MetalTarget(layer: layer, drawableSize: drawableSize)
            let handoff = self.layerTargets.isEmpty
                ? self.slotRing.takeLatest()
                : (latest: nil, release: [])
            let (shown, toRelease) = self.withPresentLock { () -> (FrameSlotToken?, [FrameSlotToken]) in
                self.metalTargets[id] = target
                var rel = handoff.release
                if let latest = handoff.latest {
                    if self.gpuSlots.shown == nil, latest.generation == self.activeGeneration {
                        rel.append(contentsOf: self.gpuSlots.adoptShown(latest))
                    } else if latest != self.gpuSlots.shown {
                        rel.append(latest)
                    }
                }
                return (self.gpuSlots.shown, Array(Set(rel)))
            }
            for old in toRelease {
                self.reader.release(generation: old.generation, slot: old.slot)
            }
            if let shown, drawableSize.width >= 1, drawableSize.height >= 1 {
                self.presentQueue.async { [weak self] in
                    self?.redraw(shown, targetID: id)
                }
            }
            self.startIfNeeded()
            self.updateIdleTimer()
        }
    }

    func updateMetalDrawableSize(_ id: UUID, drawableSize: CGSize) {
        queue.async {
            let shown = self.withPresentLock { () -> FrameSlotToken? in
                guard let target = self.metalTargets[id] else { return nil }
                target.drawableSize = drawableSize
                return self.gpuSlots.shown
            }
            if let shown, drawableSize.width >= 1, drawableSize.height >= 1 {
                self.presentQueue.async { [weak self] in
                    self?.redraw(shown, targetID: id)
                }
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
            let keepForOverview = !self.slowPresenters.isEmpty && self.layerTargets.isEmpty
            let (removedMetal, keptForOverview, drainedMetal) = self.withPresentLock {
                () -> (Bool, FrameSlotToken?, [FrameSlotToken]) in
                let removed = self.metalTargets.removeValue(forKey: id) != nil
                guard removed, self.metalTargets.isEmpty else { return (removed, nil, []) }
                var toRelease: [FrameSlotToken]
                var kept: FrameSlotToken?
                if keepForOverview {
                    let outcome = self.gpuSlots.drainAllPreservingShown()
                    kept = outcome.shown
                    toRelease = outcome.release
                } else {
                    toRelease = self.gpuSlots.drainAll()
                }
                if let pending = self.mailbox.clearPending(), pending != kept {
                    toRelease.append(pending)
                }
                return (true, kept, Array(Set(toRelease)))
            }
            var toRelease = Set(drainedMetal)
            if let keptForOverview {
                if keptForOverview.generation == self.activeGeneration {
                    for old in self.slotRing.adoptShown(keptForOverview) where old != keptForOverview {
                        toRelease.insert(old)
                    }
                } else {
                    toRelease.insert(keptForOverview)
                }
            }
            for old in toRelease {
                self.reader.release(generation: old.generation, slot: old.slot)
            }
            let removedLayer = self.layerTargets.removeValue(forKey: id) != nil
            guard removedMetal || removedLayer else { return }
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
            let heldNow = self.currentHeldCount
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
            self.mostHeld = heldNow
            completion(stats)
        }
    }

    private var currentHeldCount: Int {
        let metalHeld = withPresentLock {
            gpuSlots.heldCount + (mailbox.hasPending ? 1 : 0)
        }
        return metalHeld + slotRing.heldCount
    }

    private func currentShownSurface() -> IOSurfaceRef? {
        let metalShown = withPresentLock { gpuSlots.shown }
        guard let shown = metalShown ?? slotRing.shown,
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
        let noMetal = withPresentLock { metalTargets.isEmpty }
        if noMetal && layerTargets.isEmpty && slowPresenters.isEmpty {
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
        let noMetal = withPresentLock { metalTargets.isEmpty }
        guard running, noMetal, layerTargets.isEmpty,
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
        let imported = handle.flatMap { metalPresenter?.device.makeSharedEvent(handle: $0) }
        withPresentLock { sharedEvent = imported }
        let gpuSync = imported != nil
        if let reason = reader.open(service: service, gpuSync: gpuSync) {
            withPresentLock { sharedEvent = nil }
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
        let (drainedMetal, targets) = withPresentLock { () -> ([FrameSlotToken], [MetalTarget]) in
            activeGeneration = 0
            currentSurfaceFormat = .sdrBGRA8
            sharedEvent = nil
            var tokens = gpuSlots.drainAll()
            if let pending = mailbox.clearPending() {
                tokens.append(pending)
            }
            return (Array(Set(tokens)), Array(metalTargets.values))
        }
        for old in drainedMetal {
            reader.release(generation: old.generation, slot: old.slot)
        }
        for old in slotRing.drainAll() {
            reader.release(generation: old.generation, slot: old.slot)
        }
        leavingWakeArmed = false
        metalPresenter?.clearSlots()
        reader.close()
        slots = nil
        if let presenter = metalPresenter, !targets.isEmpty {
            presentQueue.async {
                for target in targets {
                    presenter.clear(layer: target.layer)
                }
            }
        }
        Self.commit(nil, to: Array(layerTargets.values))
        deliverNothingToSlowPresenters()
        if reportedCursorGlyph != nil {
            reportedCursorGlyph = nil
            let notifyGlyph = onCursorGlyphChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notifyGlyph(nil) } }
        }
        if reportedCursorShown != nil {
            reportedCursorShown = nil
            let notifyCursorShown = onCursorShownChanged
            DispatchQueue.main.async { MainActor.assumeIsolated { notifyCursorShown(true) } }
        }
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
        resetGenerations()
        detach()
        let msg = String(localized: "Four programs are already showing this machine's screen.")
        let notifyRefused = onRefused
        DispatchQueue.main.async { MainActor.assumeIsolated { notifyRefused(msg) } }
        scheduleAttach(after: Self.retryAfterRefusal)
    }

    private func publisherGone() {
        guard running else { return }
        log.info("Screen of \(self.machineName, privacy: .public): publisher went away")
        resetGenerations()
        detach()
        attach()
    }

    private func resetGenerations() {
        withPresentLock {
            _ = mailbox.clearPending()
            gpuSlots.resetForNewGeneration()
        }
        slotRing.resetForNewGeneration()
    }

    private func newSlots(_ new: FrameReader.Slots) {
        let detectedFormat = metalPresenter?.updateSlots(
            generation: new.generation,
            width: new.width,
            height: new.height,
            surfaces: new.surfaces
        ) ?? .sdrBGRA8
        let targetsToReconfigure = withPresentLock { () -> [MetalTarget] in
            activeGeneration = new.generation
            _ = mailbox.clearPending()
            gpuSlots.resetForNewGeneration()
            guard detectedFormat != currentSurfaceFormat else { return [] }
            currentSurfaceFormat = detectedFormat
            return Array(metalTargets.values)
        }
        if !targetsToReconfigure.isEmpty {
            presentQueue.async {
                for target in targetsToReconfigure {
                    MetalScreenPresenter.applyColorFormat(detectedFormat, to: target.layer)
                }
            }
        }
        slotRing.resetForNewGeneration()
        leavingWakeArmed = false
        slots = new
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

        if metalPresenter != nil {
            let pending = PendingMetalFrame(token: token, hostTime: frame.host_time, signalValue: frame.signal_value)
            let (hasMetal, superseded, startDrain, metalHeld) = withPresentLock {
                () -> (Bool, FrameSlotToken?, Bool, Int) in
                guard !metalTargets.isEmpty else { return (false, nil, false, 0) }
                let outcome = mailbox.enqueue(pending)
                let held = gpuSlots.heldCount + (mailbox.hasPending ? 1 : 0)
                return (true, outcome.superseded, outcome.shouldStartDrain, held)
            }
            if hasMetal {
                if let superseded {
                    reader.release(generation: superseded.generation, slot: superseded.slot)
                    skippedCount += 1
                }
                let surface = slots.surfaces[Int(token.slot)]
                deliverToSlowPresenters(surface)
                updateReportedMetadata(width: token.width, height: token.height)
                mostHeld = max(mostHeld, metalHeld + slotRing.heldCount)
                if startDrain {
                    presentQueue.async { [weak self] in
                        self?.drainMetalMailbox()
                    }
                }
                return
            }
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

    private func drainMetalMailbox() {
        guard let presenter = metalPresenter else { return }
        while true {
            let step = withPresentLock { () -> (frame: PendingMetalFrame, current: Bool, targets: [MetalTarget], event: MTLSharedEvent?)? in
                guard let next = mailbox.takeNext() else { return nil }
                guard next.token.generation == activeGeneration else {
                    return (next, false, [], nil)
                }
                gpuSlots.beginPresenting(next.token)
                return (next, true, Array(metalTargets.values), sharedEvent)
            }
            guard let step else { return }
            if !step.current { continue }

            let frame = step.frame
            let token = frame.token
            var anyPresented = false

            for target in step.targets {
                withPresentLock { gpuSlots.addGpuRead(token) }
                let ok = presenter.present(
                    slotIndex: Int(token.slot),
                    generation: token.generation,
                    to: target.layer,
                    drawableSize: target.drawableSize,
                    waitEvent: step.event,
                    waitValue: frame.signalValue,
                    onCompleted: { [weak self] in
                        guard let self else { return }
                        if let release = self.withPresentLock({ self.gpuSlots.finishGpuRead(token) }) {
                            self.reader.release(generation: release.generation, slot: release.slot)
                        }
                    },
                    onPresented: { [weak self] presentedTime in
                        self?.queue.async {
                            self?.presentLatency.record(hostTime: frame.hostTime, presentedTime: presentedTime)
                        }
                    }
                )
                if ok {
                    anyPresented = true
                } else if let release = withPresentLock({ gpuSlots.finishGpuRead(token) }) {
                    reader.release(generation: release.generation, slot: release.slot)
                }
            }

            let (releases, heldNow) = withPresentLock {
                let rel = gpuSlots.finishPresenting(token, succeeded: anyPresented)
                let held = gpuSlots.heldCount + (mailbox.hasPending ? 1 : 0)
                return (rel, held)
            }
            for old in releases {
                reader.release(generation: old.generation, slot: old.slot)
            }

            let committedAt = mach_absolute_time()
            queue.async { [weak self] in
                guard let self else { return }
                if anyPresented {
                    self.latency.record(hostTime: frame.hostTime, committedAt: committedAt)
                    self.shownCount += 1
                } else {
                    self.skippedCount += 1
                }
                self.mostHeld = max(self.mostHeld, heldNow)
            }
        }
    }

    private func redraw(_ token: FrameSlotToken, targetID: UUID) {
        guard let presenter = metalPresenter else { return }
        let target = withPresentLock { () -> MetalTarget? in
            guard token.generation == activeGeneration,
                  let target = metalTargets[targetID]
            else { return nil }
            gpuSlots.beginPresenting(token)
            gpuSlots.addGpuRead(token)
            return target
        }
        guard let target else { return }

        let ok = presenter.present(
            slotIndex: Int(token.slot),
            generation: token.generation,
            to: target.layer,
            drawableSize: target.drawableSize,
            waitEvent: nil,
            waitValue: 0,
            onCompleted: { [weak self] in
                guard let self else { return }
                if let release = self.withPresentLock({ self.gpuSlots.finishGpuRead(token) }) {
                    self.reader.release(generation: release.generation, slot: release.slot)
                }
            },
            onPresented: { _ in }
        )
        if !ok, let release = withPresentLock({ gpuSlots.finishGpuRead(token) }) {
            reader.release(generation: release.generation, slot: release.slot)
        }
        let releases = withPresentLock {
            gpuSlots.finishPresenting(token, succeeded: false)
        }
        for old in releases {
            reader.release(generation: old.generation, slot: old.slot)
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
