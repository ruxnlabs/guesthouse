// SPDX-License-Identifier: GPL-2.0-or-later
import CoreGraphics
import Foundation

/// How big a machine's screen should be so that it fills its window exactly. The window's size in
/// points is the machine's screen size in points; what changes is how many pixels it is drawn
/// with. Sharp asks for twice the points each way and 200% scaling, so every pixel of a Retina
/// display is the machine's own; Standard asks for the points as pixels and the Mac scales the
/// picture up, which is lighter on the GPU.
nonisolated struct WantedScreen: Equatable {
    var pointsWidth: Int
    var pointsHeight: Int
    var pixelsWidth: Int
    var pixelsHeight: Int
    /// The scaling the machine is asked to set: 200 for Sharp, 100 for Standard.
    var scalingPercent: Int
    /// The host display's maximum refresh rate in Hz (clamped to 1..=240, 0 defaults to 60).
    var refreshHz: Int = 60

    /// The smallest and largest screens a machine is asked for, in pixels.
    static let leastPixels = CGSize(width: 640, height: 400)
    static let mostPixels = CGSize(width: 7680, height: 4320)
    static let defaultRefreshHz = 60
    static let minRefreshHz = 30
    static let maxRefreshHz = 240
    static let presetResolutions = ["1920x1080", "2560x1440", "3840x2160"]
    static let presetRefreshRates = [60, 90, 120, 144, 165, 240]
    static let defaultResolution = "1920x1080"

    static func clampedRefreshHz(_ hz: Int) -> Int {
        hz <= 0 ? defaultRefreshHz : min(max(hz, 1), maxRefreshHz)
    }

    static func clampedFixedRefreshHz(_ hz: Int) -> Int {
        hz <= 0 ? defaultRefreshHz : min(max(hz, minRefreshHz), maxRefreshHz)
    }

    /// Fixed resolution + refresh rate chosen when size does not follow the window.
    static func fixed(resolution: String, refreshHz: Int, sharp: Bool) -> WantedScreen? {
        let parts = resolution.split(separator: "x", maxSplits: 1)
        guard parts.count == 2, let rawW = Int(parts[0]), let rawH = Int(parts[1]),
              rawW > 0, rawH > 0
        else { return nil }
        let factor = sharp ? 2 : 1
        let width = min(max(rawW & ~1, Int(leastPixels.width)), Int(mostPixels.width))
        let height = min(max(rawH & ~1, Int(leastPixels.height)), Int(mostPixels.height))
        return WantedScreen(
            pointsWidth: width / factor, pointsHeight: height / factor,
            pixelsWidth: width, pixelsHeight: height,
            scalingPercent: sharp ? 200 : 100,
            refreshHz: clampedFixedRefreshHz(refreshHz))
    }

    static func wanted(points: CGSize, sharp: Bool, refreshHz: Int = defaultRefreshHz) -> WantedScreen {
        let factor = sharp ? 2 : 1
        // Even sizes only: guests' display modes and video encoders do not take odd ones.
        func even(_ value: CGFloat) -> Int { Int(value.rounded(.down)) & ~1 }
        let width = min(max(even(points.width) * factor, Int(leastPixels.width)), Int(mostPixels.width))
        let height = min(max(even(points.height) * factor, Int(leastPixels.height)), Int(mostPixels.height))
        return WantedScreen(
            pointsWidth: width / factor, pointsHeight: height / factor,
            pixelsWidth: width, pixelsHeight: height,
            scalingPercent: sharp ? 200 : 100,
            refreshHz: clampedRefreshHz(refreshHz))
    }

    /// "1180 × 696 points, 2360 × 1392 pixels" for the window's subtitle and the note.
    var text: String {
        String(localized: "\(String(pointsWidth)) × \(String(pointsHeight)) points, \(String(pixelsWidth)) × \(String(pixelsHeight)) pixels")
    }
}

/// A machine's screen preferences, kept by the app (not in the machine's file): whether its size
/// follows its window, and whether it is drawn Sharp or Standard on a Retina display.
nonisolated enum ScreenPrefs {
    static let showStatisticsKey = "showScreenStatistics"
    static var sharedDefaults: UserDefaults {
        if ProcessInfo.processInfo.environment["GUESTHOUSE_SUPPORT_DIR"] != nil {
            return UserDefaults(suiteName: "com.ruxn.guesthouse.test") ?? .standard
        }
        if Bundle.main.bundleIdentifier == "com.ruxn.guesthouse" {
            return .standard
        }
        return UserDefaults(suiteName: "com.ruxn.guesthouse") ?? .standard
    }

    static func followsKey(_ machine: String) -> String { "screenFollowsWindow." + machine }
    static func sharpKey(_ machine: String) -> String { "screenSharp." + machine }
    static func opensFullscreenKey(_ machine: String) -> String { "screenOpensFullscreen." + machine }
    static func hideBarKey(_ machine: String) -> String { "screenHideBar." + machine }
    static func fixedResolutionKey(_ machine: String) -> String { "screenFixedResolution." + machine }
    static func fixedRefreshHzKey(_ machine: String) -> String { "screenFixedRefreshHz." + machine }
    static let fullscreenMonitorKey = "fullscreenMonitor"
    static let shortcutsOnFocusKey = "shortcutsOnFocus"

    static func follows(_ machine: String, defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: followsKey(machine)) as? Bool ?? true
    }

    static func sharp(_ machine: String, defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: sharpKey(machine)) as? Bool ?? true
    }

    static func opensFullscreen(_ machine: String, defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: opensFullscreenKey(machine)) as? Bool ?? false
    }

    static func hideBar(_ machine: String, defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: hideBarKey(machine)) as? Bool ?? false
    }

    static func fixedResolution(_ machine: String, defaults: UserDefaults = .standard) -> String {
        defaults.string(forKey: fixedResolutionKey(machine)) ?? WantedScreen.defaultResolution
    }

    static func fixedRefreshHz(_ machine: String, defaults: UserDefaults = .standard) -> Int {
        let value = defaults.integer(forKey: fixedRefreshHzKey(machine))
        return value > 0 ? WantedScreen.clampedFixedRefreshHz(value) : WantedScreen.defaultRefreshHz
    }

    static func fullscreenMonitor(defaults: UserDefaults = .standard) -> String {
        defaults.string(forKey: fullscreenMonitorKey) ?? ""
    }

    static func shortcutsOnFocus(defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: shortcutsOnFocusKey) as? Bool ?? true
    }
}

/// Whether a window's size changed by more than a few points between two frames.
nonisolated enum WindowJump {
    static let threshold: CGFloat = 4

    static func isJump(from old: CGRect, to new: CGRect) -> Bool {
        abs(new.width - old.width) > threshold || abs(new.height - old.height) > threshold
    }
}
