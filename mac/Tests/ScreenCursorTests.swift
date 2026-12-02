// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import CoreGraphics
import Testing

struct ScreenCursorTests {
    @Test func pictureRectFitsWithLetterboxingAndZeroChecks() {
        #expect(ScreenCursor.pictureRect(in: .zero, pictureSize: (1280, 800)) == .zero)
        #expect(ScreenCursor.pictureRect(in: CGSize(width: 800, height: 600), pictureSize: (0, 800)) == .zero)

        let exact = ScreenCursor.pictureRect(in: CGSize(width: 1280, height: 800), pictureSize: (1280, 800))
        #expect(exact == CGRect(x: 0, y: 0, width: 1280, height: 800))

        // 16:10 picture inside wide 16:9 view is pillarboxed horizontally.
        let pillar = ScreenCursor.pictureRect(in: CGSize(width: 1600, height: 800), pictureSize: (1280, 800))
        #expect(pillar == CGRect(x: 160, y: 0, width: 1280, height: 800))

        // 16:10 picture inside tall square view is letterboxed vertically.
        let letter = ScreenCursor.pictureRect(in: CGSize(width: 640, height: 640), pictureSize: (1280, 800))
        #expect(letter == CGRect(x: 0, y: 120, width: 640, height: 400))
    }

    @Test func hidesHostCursorOnlyOverActiveWindowsPicture() {
        let view = CGSize(width: 1000, height: 600)
        let picture = (width: 1280, height: 800) // fitted rect: x=20..980, y=0..600
        let inside = CGPoint(x: 500, y: 300)

        #expect(ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ))

        // Linux guests use a hardware cursor plane and do not draw into the frame.
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: false, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ))

        // Letterbox bar outside the picture rect keeps host cursor visible.
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: false, point: CGPoint(x: 10, y: 300), viewSize: view, pictureSize: picture
        ))

        // Windowed resize edges stay visible; full screen has no resize edge.
        let nearLeft = CGPoint(x: 2, y: 300)
        let fullPicture = (width: 1000, height: 600)
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: false, point: nearLeft, viewSize: view, pictureSize: fullPicture
        ))
        #expect(ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: true, point: nearLeft, viewSize: view, pictureSize: fullPicture
        ))

        let nearBottom = CGPoint(x: 500, y: 598)
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: false, point: nearBottom, viewSize: view, pictureSize: fullPicture
        ))

        // Inactive states never hide the host cursor.
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: false, keyWindow: true, liveResizing: false,
            pointerInside: true, fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ))
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: false, liveResizing: false,
            pointerInside: true, fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ))
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: true,
            pointerInside: true, fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ))
        #expect(!ScreenCursor.shouldHideHostCursor(
            guestDrawsCursor: true, showing: true, keyWindow: true, liveResizing: false,
            pointerInside: false, fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ))
    }

    @Test func hardwareCursorOverridesSoftwareHideAndBuildsScaledCursor() {
        let view = CGSize(width: 1280, height: 720)
        let picture = (width: 2560, height: 1440)
        let inside = CGPoint(x: 640, y: 360)

        #expect(ScreenCursor.appearance(
            hasHardwareCursor: true, hardwareCursorShown: true, guestDrawsCursor: true,
            showing: true, keyWindow: true, liveResizing: false, pointerInside: true,
            fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ) == .guestHardware)

        #expect(ScreenCursor.appearance(
            hasHardwareCursor: true, hardwareCursorShown: false, guestDrawsCursor: false,
            showing: true, keyWindow: true, liveResizing: false, pointerInside: true,
            fullScreen: false, point: inside, viewSize: view, pictureSize: picture
        ) == .hidden)

        // Edge keeps system resize cursor even with hardware cursor active.
        #expect(ScreenCursor.appearance(
            hasHardwareCursor: true, hardwareCursorShown: true, guestDrawsCursor: true,
            showing: true, keyWindow: true, liveResizing: false, pointerInside: true,
            fullScreen: false, point: CGPoint(x: 1, y: 360), viewSize: view, pictureSize: picture
        ) == .systemDefault)

        let bgra = Data(repeating: 0xFF, count: 16 * 16 * 4)
        let glyph = GuestCursorGlyph(width: 16, height: 16, hotX: 4, hotY: 6, bgra: bgra)
        let cursor = ScreenCursor.makeCursor(from: glyph, pointScale: 0.5)
        #expect(cursor != nil)
        #expect(cursor?.image.size == NSSize(width: 8, height: 8))
        #expect(cursor?.hotSpot == NSPoint(x: 2, y: 3))
    }
}
