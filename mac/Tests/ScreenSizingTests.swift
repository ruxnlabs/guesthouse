// SPDX-License-Identifier: GPL-2.0-or-later
import XCTest

final class FixedScreenSizingTests: XCTestCase {
    func testFixedScreenParsesAndClampsRefreshRate() {
        let sdr = WantedScreen.fixed(resolution: "2560x1440", refreshHz: 144, sharp: false)
        XCTAssertEqual(
            sdr,
            WantedScreen(
                pointsWidth: 2560, pointsHeight: 1440,
                pixelsWidth: 2560, pixelsHeight: 1440,
                scalingPercent: 100, refreshHz: 144))

        let sharp = WantedScreen.fixed(resolution: "3840x2160", refreshHz: 500, sharp: true)
        XCTAssertEqual(
            sharp,
            WantedScreen(
                pointsWidth: 1920, pointsHeight: 1080,
                pixelsWidth: 3840, pixelsHeight: 2160,
                scalingPercent: 200, refreshHz: 240))

        let lowHz = WantedScreen.fixed(resolution: "1920x1080", refreshHz: 10, sharp: false)
        XCTAssertEqual(lowHz?.refreshHz, 30)

        XCTAssertNil(WantedScreen.fixed(resolution: "invalid", refreshHz: 60, sharp: false))
    }

    func testScreenPrefsDefaultsAndKeys() {
        let suiteName = "com.ruxn.guesthouse.tests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }

        XCTAssertTrue(ScreenPrefs.follows("m1", defaults: defaults))
        XCTAssertTrue(ScreenPrefs.sharp("m1", defaults: defaults))
        XCTAssertFalse(ScreenPrefs.opensFullscreen("m1", defaults: defaults))
        XCTAssertFalse(ScreenPrefs.hideBar("m1", defaults: defaults))
        XCTAssertEqual(ScreenPrefs.fixedResolution("m1", defaults: defaults), "1920x1080")
        XCTAssertEqual(ScreenPrefs.fixedRefreshHz("m1", defaults: defaults), 60)
        XCTAssertEqual(ScreenPrefs.fullscreenMonitor(defaults: defaults), "")
        XCTAssertTrue(ScreenPrefs.shortcutsOnFocus(defaults: defaults))
    }
}
