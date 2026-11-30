// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import Testing

struct ReleaseChordTests {
    private let control: NSEvent.ModifierFlags = .control
    private let option: NSEvent.ModifierFlags = .option
    private let both: NSEvent.ModifierFlags = [.control, .option]

    /// The answers to a run of modifier changes, one for each.
    private func given(_ chord: inout ReleaseChord, _ steps: [NSEvent.ModifierFlags]) -> [Bool] {
        steps.map { chord.modifiersChanged($0) }
    }

    @Test func tapOfBothReleasesWhenEitherGoesUp() {
        var chord = ReleaseChord()
        #expect(given(&chord, [control, both, option]) == [false, false, true])

        var other = ReleaseChord()
        #expect(given(&other, [option, both, control]) == [false, false, true])
    }

    @Test func releasesOnlyOnce() {
        var chord = ReleaseChord()
        #expect(given(&chord, [control, both, option, []]) == [false, false, true, false])
    }

    @Test func controlOptionTIsNotATap() {
        var chord = ReleaseChord()
        #expect(given(&chord, [control, both]) == [false, false])
        chord.keyDown()
        #expect(given(&chord, [option, []]) == [false, false])
    }

    @Test func keyBeforeTheSecondModifierIsNotATap() {
        var chord = ReleaseChord()
        _ = chord.modifiersChanged(control)
        chord.keyDown()
        #expect(given(&chord, [both, option]) == [false, false])
    }

    @Test func aKeyWithNoModifierHeldChangesNothing() {
        var chord = ReleaseChord()
        chord.keyDown()
        #expect(given(&chord, [control, both, option]) == [false, false, true])
    }

    @Test func shiftOrCommandAmongThemIsNotATap() {
        var chord = ReleaseChord()
        #expect(given(&chord, [control, both, both.union(.shift), both, option]) == [false, false, false, false, false])

        var withCommand = ReleaseChord()
        #expect(given(&withCommand, [control, both, both.union(.command), option]) == [false, false, false, false])

        var shiftFirst = ReleaseChord()
        #expect(given(&shiftFirst, [.shift, [.shift, .control], [.shift, .control, .option], both, option]) == [false, false, false, false, false])
    }

    @Test func lettingGoOfOneAndPressingItAgainArmsAgain() {
        var chord = ReleaseChord()
        // Ctrl, Alt, Shift is not a tap; once Shift is up, Ctrl still down is not either.
        #expect(given(&chord, [control, both, both.union(.shift), both]) == [false, false, false, false])
        // Ctrl up ends the hold without a release, then Ctrl down and up is a tap.
        #expect(given(&chord, [option, both, option]) == [false, false, true])
    }

    @Test func commandShortcutsAreUntouched() {
        var chord = ReleaseChord()
        #expect(given(&chord, [.command, [.command, .shift], .command, []]) == [false, false, false, false])
        chord.keyDown()
        #expect(given(&chord, [.command, [.command, .control], .command]) == [false, false, false])
    }
}
