// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import MachO

/// Identifies one frame slot held from `FrameReader`.
nonisolated struct FrameSlotToken: Equatable, Sendable {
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
