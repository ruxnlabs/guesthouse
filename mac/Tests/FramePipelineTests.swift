// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import Testing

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
}
