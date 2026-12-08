// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import os

/// Says in the log, when a screen window's size changes without the person dragging it, what the
/// app had just done: capture, release, a new picture size, a click. Nothing in the app sets the
/// window's frame, so when one changes by itself this line is what explains it. Read it with
/// `log show --predicate 'category == "screen-window"'` (use /usr/bin/log in zsh).
@MainActor
final class ScreenWindowWatch {
    private let log = Logger(subsystem: "com.ruxn.guesthouse", category: "screen-window")
    private var observers: [NSObjectProtocol] = []
    private var lastFrame: CGRect
    private var steady = true
    private var recent: [(time: Date, what: String)] = []
    private let state: () -> String

    /// `state` says what the toolbar shows now (captured, pointer taken, picture size).
    init(window: NSWindow, state: @escaping () -> String) {
        lastFrame = window.frame
        self.state = state
        func observe(_ name: Notification.Name, _ body: @escaping @MainActor @Sendable (ScreenWindowWatch, NSWindow) -> Void) {
            observers.append(NotificationCenter.default.addObserver(
                forName: name, object: window, queue: .main
            ) { [weak self, weak window] _ in
                MainActor.assumeIsolated {
                    if let self, let window { body(self, window) }
                }
            })
        }
        // A drag, and full screen going in or out, are the person's.
        observe(NSWindow.willStartLiveResizeNotification) { watch, _ in watch.steady = false }
        observe(NSWindow.didEndLiveResizeNotification) { watch, window in
            watch.steady = true
            watch.lastFrame = window.frame
        }
        observe(NSWindow.willEnterFullScreenNotification) { watch, _ in watch.steady = false }
        observe(NSWindow.willExitFullScreenNotification) { watch, _ in watch.steady = false }
        observe(NSWindow.didEnterFullScreenNotification) { watch, window in
            watch.steady = true
            watch.lastFrame = window.frame
        }
        observe(NSWindow.didExitFullScreenNotification) { watch, window in
            watch.steady = true
            watch.lastFrame = window.frame
        }
        observe(NSWindow.didResizeNotification) { watch, window in watch.changed(window) }
    }

    /// Remembers something the app did, for the line that may follow.
    func note(_ what: String) {
        recent.append((Date(), what))
        if recent.count > 8 { recent.removeFirst(recent.count - 8) }
    }

    func stop() {
        observers.forEach(NotificationCenter.default.removeObserver)
        observers = []
    }

    private func changed(_ window: NSWindow) {
        let old = lastFrame
        let new = window.frame
        lastFrame = new
        guard steady, !window.inLiveResize, WindowJump.isJump(from: old, to: new) else { return }
        let now = Date()
        let events = recent.filter { now.timeIntervalSince($0.time) < 5 }
            .map { String(format: "%.2fs ago: %@", now.timeIntervalSince($0.time), $0.what) }
            .joined(separator: "; ")
        log.notice("""
            The window changed size by itself: \(Self.text(old), privacy: .public) to \
            \(Self.text(new), privacy: .public); zoomed \(window.isZoomed, privacy: .public), \
            key \(window.isKeyWindow, privacy: .public), app active \(NSApp.isActive, privacy: .public), \
            screen \(Self.text(window.screen?.visibleFrame ?? .zero), privacy: .public); \
            now: \(self.state(), privacy: .public); \
            just before: \(events.isEmpty ? "nothing in 5 seconds" : events, privacy: .public)
            """)
    }

    private static func text(_ frame: CGRect) -> String {
        "\(Int(frame.width))x\(Int(frame.height)) at \(Int(frame.minX)),\(Int(frame.minY))"
    }
}
