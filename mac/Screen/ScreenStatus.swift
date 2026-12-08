// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// What to tell the person about a machine's screen on this Mac.
nonisolated enum ScreenStatus {
    /// The picture as the open window knows it.
    enum Picture: Equatable {
        case waiting
        case showing(width: Int, height: Int, framesPerSecond: Int)
    }

    /// One line on the screen. `picture` is nil when no screen window is open.
    static func line(hasScreen: Bool, startable: Bool, machineAlive: Bool, picture: Picture?) -> String {
        guard hasScreen else { return String(localized: "This machine has no screen to show.") }
        // A machine the app runs has no picture while it is off; one run by hand may.
        if startable && !machineAlive && picture == nil {
            return String(localized: "There is no screen while the machine is turned off.")
        }
        switch picture {
        case nil:
            return String(localized: "The screen window is closed. Open Screen to see the machine.")
        case .waiting:
            return String(localized: "Waiting for the first picture from the machine.")
        case let .showing(width, height, rate):
            return String(localized: "Showing \(String(width)) × \(String(height)), \(rate) frames a second.")
        }
    }

    /// What an empty screen window says and offers.
    struct EmptyScreen: Equatable {
        enum Action: Equatable {
            /// Start the machine, as the library's Start does.
            case start
            /// Open the bug report for the picture.
            case reportProblem
        }
        var message: String
        var action: Action?
    }

    /// How long a running machine may have no picture before the window says it is not coming.
    static let pictureDelay = 5

    /// What the window shows while it has no picture: which of "still starting", "turned off" and
    /// "running but no picture" it is, and the action that fits. `secondsWithoutPicture` counts
    /// from when the machine last changed state or the picture was last lost.
    static func emptyScreen(
        name: String, state: MachineStatus, refusedReason: String?, secondsWithoutPicture: Int
    ) -> EmptyScreen {
        if let refusedReason { return EmptyScreen(message: refusedReason, action: nil) }
        switch state.state {
        case "off", "failed":
            return EmptyScreen(message: state.sentence(for: name), action: .start)
        case "starting", "stopping", "stopping_stalled":
            return EmptyScreen(message: state.sentence(for: name), action: nil)
        case "running" where secondsWithoutPicture >= pictureDelay:
            return EmptyScreen(
                message: String(localized: "The picture from \(name) is not coming."), action: .reportProblem)
        default:
            return EmptyScreen(message: String(localized: "No picture yet"), action: nil)
        }
    }

    /// The screen window's subtitle: "Running · 1180 × 696", with the window's size when the
    /// screen follows it, and a short note when the machine did not take the last size.
    static func subtitle(state: String, size: (width: Int, height: Int)?, sizeNotTaken: Bool) -> String {
        var text = state
        if let size { text += " · \(size.width) × \(size.height)" }
        if sizeNotTaken { text += " · " + String(localized: "Screen size not taken") }
        return text
    }

    /// The frames the machine sends a second, said so that a still picture does not look like a
    /// fault: a desktop nobody touches sends none.
    static func rateText(framesPerSecond: Int) -> String {
        framesPerSecond > 0
            ? String(localized: "\(framesPerSecond) frames a second")
            : String(localized: "The picture is still")
    }

    /// How to give the keyboard back and use full screen, as the screen window works.
    static var keysHelp: String {
        String(localized: "Click the picture to type into the machine. Press and let go of Control and Option together (⌃⌥) to give the keyboard back to the Mac. Control-Command-F (⌃⌘F) enters and leaves full screen.")
    }
}
