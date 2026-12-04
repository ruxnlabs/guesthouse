// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import MachO

/// Identifies one frame slot held from `FrameReader`.
nonisolated struct FrameSlotToken: Equatable, Hashable, Sendable {
    let generation: UInt32
    let slot: UInt32
    let width: Int
    let height: Int
}

/// Manages held frame slots (`shown`, `leaving`, and optionally `waiting`) so the reader never
/// holds more than 2–3 of the publisher's 8 slots and never overwrites a slot currently on screen.
///
/// - When `immediate` is true (an active screen window commits directly on arrival), a newly arrived
///   frame becomes `shown` right away, the previous `shown` moves to `leaving`, and any older
///   `leaving` slot is returned for immediate release (at most 2 slots held at once).
/// - When `immediate` is false (preview-only idle pacing), incoming frames wait in `waiting`,
///   replacing and releasing any unconsumed `waiting` frame (`skipped = true`), until `refresh()`
///   promotes `waiting` to `shown`.
nonisolated struct FrameSlotRing {
    private(set) var shown: FrameSlotToken?
    private(set) var leaving: FrameSlotToken?
    private(set) var waiting: FrameSlotToken?

    var heldCount: Int {
        (shown != nil ? 1 : 0) + (leaving != nil ? 1 : 0) + (waiting != nil ? 1 : 0)
    }

    var hasLeaving: Bool { leaving != nil }

    struct ArrivalOutcome: Equatable {
        let present: FrameSlotToken?
        let release: [FrameSlotToken]
        let skipped: Bool
    }

    mutating func arrived(_ token: FrameSlotToken, immediate: Bool) -> ArrivalOutcome {
        var release: [FrameSlotToken] = []
        if let oldLeaving = leaving {
            leaving = nil
            release.append(oldLeaving)
        }
        if immediate {
            if let oldWaiting = waiting {
                waiting = nil
                release.append(oldWaiting)
            }
            leaving = shown
            shown = token
            return ArrivalOutcome(present: token, release: release, skipped: false)
        }
        var skipped = false
        if let oldWaiting = waiting {
            release.append(oldWaiting)
            skipped = true
        }
        waiting = token
        return ArrivalOutcome(present: nil, release: release, skipped: skipped)
    }

    mutating func refresh() -> (present: FrameSlotToken?, release: [FrameSlotToken]) {
        var release: [FrameSlotToken] = []
        if let oldLeaving = leaving {
            leaving = nil
            release.append(oldLeaving)
        }
        guard let next = waiting else {
            return (nil, release)
        }
        waiting = nil
        leaving = shown
        shown = next
        return (next, release)
    }

    mutating func releaseLeaving() -> FrameSlotToken? {
        defer { leaving = nil }
        return leaving
    }

    /// Drops references when the publisher switches to a new slot generation.
    mutating func resetForNewGeneration() {
        waiting = nil
        leaving = nil
        shown = nil
    }

    /// Returns all currently held slots for release when detaching.
    mutating func drainAll() -> [FrameSlotToken] {
        var release: [FrameSlotToken] = []
        if let w = waiting { release.append(w); waiting = nil }
        if let l = leaving { release.append(l); leaving = nil }
        if let s = shown { release.append(s); shown = nil }
        return release
    }

    /// Transfers the latest held frame to another presenter and returns older slots for release.
    mutating func takeLatest() -> (latest: FrameSlotToken?, release: [FrameSlotToken]) {
        let picked = waiting ?? shown
        var release: [FrameSlotToken] = []
        if let w = waiting {
            if w != picked { release.append(w) }
            waiting = nil
        }
        if let s = shown {
            if s != picked { release.append(s) }
            shown = nil
        }
        if let l = leaving {
            if l != picked { release.append(l) }
            leaving = nil
        }
        return (picked, release)
    }

    /// Adopts a frame already shown elsewhere when returning to idle presentation.
    mutating func adoptShown(_ token: FrameSlotToken) -> [FrameSlotToken] {
        var release: [FrameSlotToken] = []
        if let w = waiting {
            if w != token { release.append(w) }
            waiting = nil
        }
        if let l = leaving {
            if l != token { release.append(l) }
            leaving = nil
        }
        if let s = shown, s != token {
            release.append(s)
        }
        shown = token
        return release
    }
}

/// Collects per-second `host_time -> CATransaction.flush()` commit latency samples in microseconds.
nonisolated struct CommitLatencyStats {
    private static let maxSamples = 1024
    private static let timebase: mach_timebase_info_data_t = {
        var info = mach_timebase_info_data_t()
        mach_timebase_info(&info)
        return info
    }()

    private var samplesUs: [UInt64] = []

    static func microseconds(from startTicks: UInt64, to endTicks: UInt64) -> UInt64? {
        guard startTicks > 0, endTicks >= startTicks, timebase.denom > 0 else { return nil }
        let delta = endTicks - startTicks
        let (ns, overflow) = delta.multipliedReportingOverflow(by: UInt64(timebase.numer))
        let totalNs = overflow ? (delta / UInt64(timebase.denom)) * UInt64(timebase.numer) : ns / UInt64(timebase.denom)
        return totalNs / 1000
    }

    mutating func record(hostTime: UInt64, committedAt: UInt64) {
        guard samplesUs.count < Self.maxSamples,
              let us = Self.microseconds(from: hostTime, to: committedAt)
        else { return }
        samplesUs.append(us)
    }

    mutating func takeSummary() -> String? {
        guard !samplesUs.isEmpty else { return nil }
        samplesUs.sort()
        let count = samplesUs.count
        let p50 = samplesUs[count / 2]
        let p95 = samplesUs[min(count - 1, (count * 95) / 100)]
        let maxUs = samplesUs[count - 1]
        samplesUs.removeAll(keepingCapacity: true)
        return "commit p50 \(p50)us p95 \(p95)us max \(maxUs)us"
    }
}

/// Centered aspect-fit viewport rectangle in drawable pixel coordinates.
nonisolated struct AspectViewport: Equatable, Sendable {
    let originX: Double
    let originY: Double
    let width: Double
    let height: Double

    static func fit(pictureWidth: Int, pictureHeight: Int, drawableWidth: Int, drawableHeight: Int) -> AspectViewport {
        guard pictureWidth > 0, pictureHeight > 0, drawableWidth > 0, drawableHeight > 0 else {
            return AspectViewport(originX: 0, originY: 0, width: max(0, Double(drawableWidth)), height: max(0, Double(drawableHeight)))
        }
        let pw = Double(pictureWidth)
        let ph = Double(pictureHeight)
        let dw = Double(drawableWidth)
        let dh = Double(drawableHeight)
        let scale = min(dw / pw, dh / ph)
        let width = pw * scale
        let height = ph * scale
        let originX = (dw - width) * 0.5
        let originY = (dh - height) * 0.5
        return AspectViewport(originX: originX, originY: originY, width: width, height: height)
    }
}

/// Collects per-second `host_time -> CAMetalDrawable.presentedTime` end-to-end latency in microseconds.
nonisolated struct PresentLatencyStats {
    private static let maxSamples = 1024
    private static let timebase: mach_timebase_info_data_t = {
        var info = mach_timebase_info_data_t()
        mach_timebase_info(&info)
        return info
    }()

    private var samplesUs: [UInt64] = []
    private var compositorSkipped = 0

    static func hostTicksToMediaTimeSeconds(_ ticks: UInt64) -> Double? {
        guard ticks > 0, timebase.denom > 0 else { return nil }
        let ratio = Double(timebase.numer) / Double(timebase.denom)
        return (Double(ticks) * ratio) / 1_000_000_000.0
    }

    mutating func record(hostTime: UInt64, presentedTime: Double) {
        guard presentedTime > 0 else {
            compositorSkipped += 1
            return
        }
        guard samplesUs.count < Self.maxSamples,
              let startSec = Self.hostTicksToMediaTimeSeconds(hostTime)
        else { return }
        let deltaUs = presentedTime >= startSec ? UInt64(((presentedTime - startSec) * 1_000_000.0).rounded()) : 0
        samplesUs.append(deltaUs)
    }

    mutating func takeSummary() -> String? {
        guard !samplesUs.isEmpty || compositorSkipped > 0 else { return nil }
        defer {
            samplesUs.removeAll(keepingCapacity: true)
            compositorSkipped = 0
        }
        if samplesUs.isEmpty {
            return "comp_skipped \(compositorSkipped)"
        }
        samplesUs.sort()
        let count = samplesUs.count
        let p50 = samplesUs[count / 2]
        let p95 = samplesUs[min(count - 1, (count * 95) / 100)]
        let maxUs = samplesUs[count - 1]
        if compositorSkipped > 0 {
            return "present p50 \(p50)us p95 \(p95)us max \(maxUs)us comp_skipped \(compositorSkipped)"
        }
        return "present p50 \(p50)us p95 \(p95)us max \(maxUs)us"
    }
}

/// Tracks slots held by Metal presentation: a slot stays held while it is either the latest
/// `shown` frame (needed for window resize redraws) or still being read by an in-flight GPU
/// command buffer, and is released the moment neither holds true.
nonisolated struct GpuSlotTracker {
    private(set) var shown: FrameSlotToken?
    private var inFlightReads: [FrameSlotToken: Int] = [:]

    var heldCount: Int {
        var unique = Set(inFlightReads.keys)
        if let shown { unique.insert(shown) }
        return unique.count
    }

    mutating func beginPresenting(_ token: FrameSlotToken) {
        inFlightReads[token, default: 0] += 1
    }

    mutating func addGpuRead(_ token: FrameSlotToken) {
        inFlightReads[token, default: 0] += 1
    }

    mutating func finishGpuRead(_ token: FrameSlotToken) -> FrameSlotToken? {
        guard let count = inFlightReads[token] else { return nil }
        if count <= 1 {
            inFlightReads.removeValue(forKey: token)
            return token != shown ? token : nil
        }
        inFlightReads[token] = count - 1
        return nil
    }

    mutating func finishPresenting(_ token: FrameSlotToken, succeeded: Bool) -> [FrameSlotToken] {
        if let count = inFlightReads[token] {
            if count <= 1 {
                inFlightReads.removeValue(forKey: token)
            } else {
                inFlightReads[token] = count - 1
            }
        }
        if succeeded {
            let oldShown = shown
            shown = token
            guard let oldShown, oldShown != token, (inFlightReads[oldShown] ?? 0) == 0 else {
                return []
            }
            return [oldShown]
        }
        guard token != shown, (inFlightReads[token] ?? 0) == 0 else {
            return []
        }
        return [token]
    }

    mutating func presentStarted(_ token: FrameSlotToken) -> [FrameSlotToken] {
        beginPresenting(token)
        addGpuRead(token)
        return finishPresenting(token, succeeded: true)
    }

    mutating func redrawStarted(_ token: FrameSlotToken) {
        addGpuRead(token)
    }

    mutating func gpuCompleted(_ token: FrameSlotToken) -> FrameSlotToken? {
        finishGpuRead(token)
    }

    mutating func resetForNewGeneration() {
        shown = nil
        inFlightReads.removeAll(keepingCapacity: true)
    }

    mutating func drainAll() -> [FrameSlotToken] {
        var unique = Set(inFlightReads.keys)
        if let shown { unique.insert(shown) }
        resetForNewGeneration()
        return unique.sorted { ($0.generation, $0.slot) < ($1.generation, $1.slot) }
    }

    /// Adopts a frame handed off from another presenter so resize/open redraws can show it immediately.
    mutating func adoptShown(_ token: FrameSlotToken) -> [FrameSlotToken] {
        let oldShown = shown
        shown = token
        guard let oldShown, oldShown != token, (inFlightReads[oldShown] ?? 0) == 0 else {
            return []
        }
        return [oldShown]
    }

    /// Drains GPU tracking when Metal windows close while preserving the last `shown` slot for fallback presenters.
    mutating func drainAllPreservingShown() -> (shown: FrameSlotToken?, release: [FrameSlotToken]) {
        let kept = shown
        var unique = Set(inFlightReads.keys)
        if let kept {
            unique.remove(kept)
        }
        resetForNewGeneration()
        return (kept, unique.sorted { ($0.generation, $0.slot) < ($1.generation, $1.slot) })
    }
}

/// Frame queued for asynchronous presentation on the dedicated Metal presentation queue.
nonisolated struct PendingMetalFrame: Equatable, Sendable {
    let token: FrameSlotToken
    let hostTime: UInt64
    let signalValue: UInt64
}

/// Single-slot latest-frame mailbox between the Mach reader queue and `presentQueue` so
/// `nextDrawable()` turnaround never blocks `rmframes` slot delivery or releases.
nonisolated struct MetalPresentMailbox {
    private(set) var pending: PendingMetalFrame?
    private(set) var draining = false

    var hasPending: Bool { pending != nil }

    mutating func enqueue(_ frame: PendingMetalFrame) -> (superseded: FrameSlotToken?, shouldStartDrain: Bool) {
        let superseded = pending?.token
        pending = frame
        if draining {
            return (superseded, false)
        }
        draining = true
        return (superseded, true)
    }

    mutating func takeNext() -> PendingMetalFrame? {
        guard let next = pending else {
            draining = false
            return nil
        }
        pending = nil
        return next
    }

    mutating func clearPending() -> FrameSlotToken? {
        defer { pending = nil }
        return pending?.token
    }
}
