// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import CoreGraphics

nonisolated struct GuestCursorGlyph: Equatable, Sendable {
    let width: Int
    let height: Int
    let hotX: Int
    let hotY: Int
    let bgra: Data
}

nonisolated struct GuestCursorState: Equatable, Sendable {
    let x: Int32
    let y: Int32
    let shown: Bool
}

/// Decides what Mac cursor to display over a guest screen: macOS default (edges/inactive),
/// hidden (guest software cursor or hidden hardware cursor), or a scaled guest hardware glyph.
nonisolated enum ScreenCursor {
    enum CursorAppearance: Equatable, Sendable {
        case systemDefault
        case hidden
        case guestHardware
    }

    /// Width of the inner window border where AppKit handles resize cursors and window resizing.
    static let resizeEdgeMargin: CGFloat = 4

    /// Where the aspect-fitted guest picture sits inside a view of `viewSize`.
    static func pictureRect(in viewSize: CGSize, pictureSize: (width: Int, height: Int)) -> CGRect {
        guard viewSize.width > 0, viewSize.height > 0, pictureSize.width > 0, pictureSize.height > 0 else {
            return .zero
        }
        let picWidth = CGFloat(pictureSize.width)
        let picHeight = CGFloat(pictureSize.height)
        let scale = min(viewSize.width / picWidth, viewSize.height / picHeight)
        let width = picWidth * scale
        let height = picHeight * scale
        return CGRect(
            x: (viewSize.width - width) / 2,
            y: (viewSize.height - height) / 2,
            width: width,
            height: height
        )
    }

    static func isPointerOnGuestPicture(
        showing: Bool,
        keyWindow: Bool,
        liveResizing: Bool,
        pointerInside: Bool,
        fullScreen: Bool,
        point: CGPoint,
        viewSize: CGSize,
        pictureSize: (width: Int, height: Int)?
    ) -> Bool {
        guard showing, keyWindow, !liveResizing, pointerInside, let pictureSize else {
            return false
        }
        let rect = pictureRect(in: viewSize, pictureSize: pictureSize)
        guard rect.contains(point) else {
            return false
        }
        if !fullScreen {
            if point.x < resizeEdgeMargin
                || point.x > viewSize.width - resizeEdgeMargin
                || point.y > viewSize.height - resizeEdgeMargin
            {
                return false
            }
        }
        return true
    }

    static func appearance(
        hasHardwareCursor: Bool,
        hardwareCursorShown: Bool,
        guestDrawsCursor: Bool,
        showing: Bool,
        keyWindow: Bool,
        liveResizing: Bool,
        pointerInside: Bool,
        fullScreen: Bool,
        point: CGPoint,
        viewSize: CGSize,
        pictureSize: (width: Int, height: Int)?
    ) -> CursorAppearance {
        guard isPointerOnGuestPicture(
            showing: showing,
            keyWindow: keyWindow,
            liveResizing: liveResizing,
            pointerInside: pointerInside,
            fullScreen: fullScreen,
            point: point,
            viewSize: viewSize,
            pictureSize: pictureSize
        ) else {
            return .systemDefault
        }
        if hasHardwareCursor {
            return hardwareCursorShown ? .guestHardware : .hidden
        }
        return guestDrawsCursor ? .hidden : .systemDefault
    }

    /// Whether the Mac's cursor should be hidden at `point` (in flipped view coordinates).
    static func shouldHideHostCursor(
        guestDrawsCursor: Bool,
        showing: Bool,
        keyWindow: Bool,
        liveResizing: Bool,
        pointerInside: Bool,
        fullScreen: Bool,
        point: CGPoint,
        viewSize: CGSize,
        pictureSize: (width: Int, height: Int)?
    ) -> Bool {
        appearance(
            hasHardwareCursor: false,
            hardwareCursorShown: false,
            guestDrawsCursor: guestDrawsCursor,
            showing: showing,
            keyWindow: keyWindow,
            liveResizing: liveResizing,
            pointerInside: pointerInside,
            fullScreen: fullScreen,
            point: point,
            viewSize: viewSize,
            pictureSize: pictureSize
        ) == .hidden
    }

    /// Converts a premultiplied BGRA8 guest cursor glyph into an `NSCursor` scaled to `pointScale`
    /// points per guest pixel (clamping hotSpot inside image bounds).
    static func makeCursor(from glyph: GuestCursorGlyph, pointScale: CGFloat) -> NSCursor? {
        guard glyph.width > 0, glyph.height > 0, pointScale > 0 else { return nil }
        let expectedBytes = glyph.width * glyph.height * 4
        guard glyph.bgra.count >= expectedBytes else { return nil }

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.premultipliedFirst.rawValue
        guard let ctx = CGContext(
            data: nil,
            width: glyph.width,
            height: glyph.height,
            bitsPerComponent: 8,
            bytesPerRow: glyph.width * 4,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ), let dest = ctx.data else {
            return nil
        }
        glyph.bgra.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            memcpy(dest, base, expectedBytes)
        }
        guard let cgImage = ctx.makeImage() else { return nil }
        let size = NSSize(
            width: max(1, CGFloat(glyph.width) * pointScale),
            height: max(1, CGFloat(glyph.height) * pointScale)
        )
        let image = NSImage(cgImage: cgImage, size: size)
        let hotX = min(max(0, CGFloat(glyph.hotX) * pointScale), size.width - 1)
        let hotY = min(max(0, CGFloat(glyph.hotY) * pointScale), size.height - 1)
        return NSCursor(image: image, hotSpot: NSPoint(x: hotX, y: hotY))
    }
}
