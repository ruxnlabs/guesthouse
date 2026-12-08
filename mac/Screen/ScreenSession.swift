// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
@preconcurrency import IOSurface
import Observation
import os
@preconcurrency import QuartzCore

/// One machine's screen: reads its frames off the main thread, commits directly to open window
/// layers, gives slots back, and attaches again when the publisher comes back.
@Observable
final class ScreenSession {
    enum State: Equatable, Sendable {
        case waiting
        case showing
    }

    let machineName: String
    /// The machine's folder, which names it.
    let machineID: String
    /// The machine as the core knows it, for its settings in machine.json.
    private let agentID: String
    /// `windows`, `linux`, etc. Windows guests composite their cursor into the picture.
    let machineKind: String
    let service: String
    let qmpSocket: String?
    /// The machine's input while the window is open and the machine has a QMP socket.
    private(set) var input: GuestInput?
    /// The socket of a Linux or Windows machine's clipboard port.
    let clipboardSocket: String?
    /// The machine's clipboard while a window is open and the person shares it (Hardware).
    @ObservationIgnored private var clipboard: GuestClipboard?
    @ObservationIgnored private var clipboardTimer: Timer?
    /// How often the Mac's clipboard and the guest's are looked at.
    private static let clipboardInterval: TimeInterval = 0.5
    /// Whether the window has the keyboard.
    var captured = false
    /// Windows guests draw their cursor into the exported frame; hiding the Mac pointer prevents
    /// two stacked pointers while hovering over the guest screen.
    var guestDrawsCursor: Bool { machineKind == "windows" }
    /// Whether the window has taken the pointer for the machine, for games: the Mac's pointer is
    /// hidden and held, and its motion goes to the machine's mouse.
    var pointerTaken = false
    /// A line about the pointer shown over the picture for a moment: how to get it back, or why
    /// it could not be taken.
    var pointerNote: String?
    /// Takes the pointer or gives it back, set by the screen window's view while it is there.
    @ObservationIgnored var togglePointer: (() -> Void)?
    private(set) var state = State.waiting
    /// The picture's size in pixels, once a frame has been shown.
    private(set) var pictureSize: (width: Int, height: Int)?
    /// Guest hardware cursor shape & visibility received over rmframes, when the guest uses one.
    private(set) var hardwareCursorGlyph: GuestCursorGlyph?
    private(set) var hardwareCursorShown = true
    var hasHardwareCursor: Bool { hardwareCursorGlyph != nil }
    /// Frames shown and skipped in the last whole second.
    private(set) var shownPerSecond = 0
    private(set) var skippedPerSecond = 0
    /// Frames the machine sent in the last whole second, whatever was done with them.
    private(set) var receivedPerSecond = 0
    /// Why the machine's frames are not coming, in words for a person, when the publisher
    /// turned this reader away. Cleared when frames start.
    private(set) var refusedReason: String?

    /// The screen windows open on this machine.
    private(set) var windowCount = 0
    @ObservationIgnored private var presenterIDs = Set<UUID>()
    @ObservationIgnored private var secondTimer: Timer?
    @ObservationIgnored private let engine: FrameEngine

    @ObservationIgnored private let onSessionChanged: ((String, ScreenSession?) -> Void)?

    private let log = Logger(subsystem: "com.ruxn.guesthouse", category: "screen")

    init(
        machine: Machine,
        service: String,
        fetchFrameSync: (@Sendable (String, @escaping @Sendable (MTLSharedEventHandle?) -> Void) -> Void)? = nil,
        onSessionChanged: ((String, ScreenSession?) -> Void)? = nil
    ) {
        machineName = machine.name
        machineID = machine.id
        agentID = machine.agentID
        machineKind = machine.kind
        self.service = service
        qmpSocket = machine.qmp
        clipboardSocket = machine.clipboard
        self.onSessionChanged = onSessionChanged
        engine = FrameEngine(service: service, machineName: machine.name, log: log) { completion in
            if let fetchFrameSync {
                fetchFrameSync(service, completion)
            } else {
                completion(nil)
            }
        }
        engine.onShowingChanged = { [weak self] newState in
            if self?.state != newState { self?.state = newState }
        }
        engine.onPictureSizeChanged = { [weak self] newSize in
            self?.pictureSize = newSize
        }
        engine.onCursorGlyphChanged = { [weak self] glyph in
            self?.hardwareCursorGlyph = glyph
        }
        engine.onCursorShownChanged = { [weak self] shown in
            self?.hardwareCursorShown = shown
        }
        engine.onRefused = { [weak self] reason in
            self?.refusedReason = reason
        }
    }

    /// Registers an active screen window's `CAMetalLayer` for zero-copy Metal presentation
    /// off the main thread, and opens the machine's input and clipboard.
    func addMetalWindowTarget(_ id: UUID, layer: CAMetalLayer, drawableSize: CGSize) {
        guard presenterIDs.insert(id).inserted else { return }
        onSessionChanged?(machineID, self)
        windowCount += 1
        if input == nil, let qmpSocket { input = GuestInput(socket: qmpSocket) }
        startClipboard()
        startSecondTimerIfNeeded()
        engine.addMetalWindowTarget(id, layer: layer, drawableSize: drawableSize)
    }

    func updateMetalDrawableSize(_ id: UUID, drawableSize: CGSize) {
        engine.updateMetalDrawableSize(id, drawableSize: drawableSize)
    }

    /// Registers an active screen window's `CALayer` for direct off-main-thread commits, and
    /// opens the machine's input and clipboard.
    func addWindowTarget(_ id: UUID, layer: CALayer, wakeLeaving: @escaping @Sendable () -> Void) {
        guard presenterIDs.insert(id).inserted else { return }
        onSessionChanged?(machineID, self)
        windowCount += 1
        if input == nil, let qmpSocket { input = GuestInput(socket: qmpSocket) }
        startClipboard()
        startSecondTimerIfNeeded()
        engine.addWindowTarget(id, layer: layer, wakeLeaving: wakeLeaving)
    }

    func removeWindowTarget(_ id: UUID) {
        guard presenterIDs.remove(id) != nil else { return }
        windowCount = max(0, windowCount - 1)
        if windowCount == 0 {
            input?.close()
            input = nil
            clipboardTimer?.invalidate()
            clipboardTimer = nil
            clipboard?.close()
            clipboard = nil
            captured = false
            pointerTaken = false
            pointerNote = nil
        }
        engine.removeWindowTarget(id)
        if presenterIDs.isEmpty { stopMainObservers() }
    }

    /// Starts showing the picture to a slow preview presenter (e.g. overview card).
    func addPresenter(_ id: UUID, interval: TimeInterval, show: @escaping @MainActor (IOSurfaceRef?) -> Void) {
        guard presenterIDs.insert(id).inserted else { return }
        onSessionChanged?(machineID, self)
        startSecondTimerIfNeeded()
        engine.addSlowPresenter(id, interval: interval) { box in
            show(box.surface)
        }
    }

    func removePresenter(_ id: UUID) {
        guard presenterIDs.remove(id) != nil else { return }
        engine.removeSlowPresenter(id)
        if presenterIDs.isEmpty { stopMainObservers() }
    }

    /// Releases the previous slot after a host display refresh.
    func releaseLeaving() {
        engine.releaseLeaving()
    }

    private func startSecondTimerIfNeeded() {
        guard secondTimer == nil else { return }
        secondTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [unowned self] _ in
            MainActor.assumeIsolated { endOfSecond() }
        }
    }

    private func stopMainObservers() {
        onSessionChanged?(machineID, nil)
        secondTimer?.invalidate()
        secondTimer = nil
        shownPerSecond = 0
        skippedPerSecond = 0
        receivedPerSecond = 0
    }

    /// While a window is open, text copied on the Mac reaches the guest when the person is at that
    /// window, and text copied in the guest reaches the Mac. The switch is read off the main thread.
    private func startClipboard() {
        guard clipboardTimer == nil, clipboardSocket != nil else { return }
        clipboardTimer = Timer.scheduledTimer(withTimeInterval: Self.clipboardInterval, repeats: true) { [unowned self] _ in
            MainActor.assumeIsolated { shareClipboard() }
        }
    }

    func shareClipboard() {
        guard let clipboardSocket else { return }
        let id = agentID
        let atTheWindow = NSApp.isActive && ScreenView.shows(self, in: NSApp.keyWindow)
        Task {
            let enabled = await Task.detached(priority: .utility) {
                Core.clipboardShared(machine: id)
            }.value
            guard windowCount > 0 else { return }
            guard enabled else {
                clipboard?.close()
                clipboard = nil
                return
            }
            if clipboard == nil { clipboard = GuestClipboard(socket: clipboardSocket, machine: id) }
            clipboard?.exchange(atTheWindow: atTheWindow)
        }
    }

    private func endOfSecond() {
        let name = machineName
        engine.snapshotSecondStats { [weak self] stats in
            let line: String? = CommandLine.arguments.contains("--print-stats") ? {
                let size = stats.size.map { "\($0.width)x\($0.height)" } ?? "none"
                let stateText = stats.isShowing ? "showing" : "waiting"
                let latency = stats.latencySummary.map { " \($0)" } ?? ""
                let present = stats.presentSummary.map { " \($0)" } ?? ""
                return "screen \(name): size \(size) received \(stats.received) shown \(stats.shown) skipped \(stats.skipped) most held \(stats.mostHeld) state \(stateText)\(latency)\(present)"
            }() : nil
            if let line {
                print(line)
                fflush(stdout)
            }
            DispatchQueue.main.async {
                guard let self else { return }
                if self.shownPerSecond != stats.shown { self.shownPerSecond = stats.shown }
                if self.skippedPerSecond != stats.skipped { self.skippedPerSecond = stats.skipped }
                if self.receivedPerSecond != stats.received { self.receivedPerSecond = stats.received }
            }
        }
    }
}
