// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit

/// Decides when a tap of Control and Option together gives the keyboard back to the Mac.
///
/// Control and Option go to the guest like any other modifiers, so Ctrl+Alt+T and the like can
/// be typed there. Only pressing the two together and letting go with nothing in between is
/// taken as the wish to leave. Feed it every modifier change and every key down; each answer
/// says whether to give the keyboard back now.
struct ReleaseChord {
    /// The modifiers that count, as AppKit reports them. Caps Lock and the like are left out.
    static let watched: NSEvent.ModifierFlags = [.control, .option, .command, .shift]
    private static let chord: NSEvent.ModifierFlags = [.control, .option]

    /// Control and Option are down alone and nothing has been pressed since: letting go of
    /// either now is a tap.
    private var armed = false
    /// Something else came in while Control or Option was down, so this hold is not a tap.
    /// It lasts until one of the two goes up.
    private var spoiled = false
    private var held: NSEvent.ModifierFlags = []

    /// The modifiers held are now `flags`. Returns true when the keyboard is to be given back.
    mutating func modifiersChanged(_ flags: NSEvent.ModifierFlags) -> Bool {
        held = flags.intersection(Self.watched)
        guard held.isSuperset(of: Self.chord) else {
            let tapped = armed
            armed = false
            spoiled = false
            return tapped
        }
        if held == Self.chord {
            armed = !spoiled
        } else {
            armed = false
            spoiled = true
        }
        return false
    }

    /// A key other than a modifier went down. It makes a combination of it, not a tap.
    mutating func keyDown() {
        guard !held.isDisjoint(with: Self.chord) else { return }
        armed = false
        spoiled = true
    }
}
