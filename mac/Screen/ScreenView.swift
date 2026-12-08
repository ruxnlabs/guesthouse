// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
@preconcurrency import IOSurface
@preconcurrency import Metal
@preconcurrency import QuartzCore
import SwiftUI

/// The guest's screen: a layer whose contents is the frame's IOSurface, so the window server
/// composites the device's pixels as they are, with no copy of ours. The layer fits the picture
/// inside the view keeping its shape, on black.
///
/// Clicking captures the keyboard; ⌃⌥ pressed together lets it go, as does the window losing
/// focus or closing. Every held key and button is let go whenever the keyboard is.
///
/// For a game the view takes the pointer as well (Machine > Take the Pointer for Games, ⌃⌘G): the
/// Mac's pointer is hidden and held in the middle of the picture, and how far the hand moves goes
/// to the machine's mouse. ⌃⌘G again gives it back, and so does everything that lets the keyboard
/// go.
final class ScreenView: NSView {
    private let session: ScreenSession
    private let pictureLayer = CALayer()
    private let metalLayer: CAMetalLayer?
    private var displayLink: CADisplayLink?
    private var windowObservers: [NSObjectProtocol] = []
    /// Logs a window size change that nobody dragged (see ScreenWindowWatch).
    private var watch: ScreenWindowWatch?
    private var lastPictureSize: (width: Int, height: Int)?
    private let presenterID = UUID()

    private var pointerInside = false
    private var liveResizing = false
    private var activeCursorAppearance: ScreenCursor.CursorAppearance = .systemDefault
    private var cachedGuestCursorGlyph: GuestCursorGlyph?
    private var cachedGuestCursorScale: CGFloat = 0
    private var cachedGuestCursor: NSCursor?

    private static let hiddenCursor: NSCursor = {
        let image = NSImage(size: NSSize(width: 1, height: 1))
        return NSCursor(image: image, hotSpot: .zero)
    }()

    /// Told the view's size in points, screen max refresh rate in Hz, and backing scale when a
    /// resize of the window ends, when its screen changes, and once when it first has a size.
    var onSizeSettled: ((CGSize, Int, CGFloat) -> Void)?
    /// Called when the person drops host files or folders onto the guest's screen.
    var onDropFiles: (([URL]) -> Void)?
    private var told: CGSize = .zero
    private var toldRefreshHz = 0
    private var toldScale: CGFloat = 0
    /// The preferences' stamp last seen (see the representable).
    fileprivate var stamp = Int.min

    /// Decides when a tap of Control and Option gives the keyboard back.
    private var releaseChord = ReleaseChord()
    /// The same keys as they are written for a person.
    static let releaseSymbols = "⌃⌥"
    /// The key that takes the pointer and gives it back, with ⌃⌘, as the menu has it.
    static let pointerKey = "g"
    static let pointerSymbols = "⌃⌘G"
    /// How long a line about the pointer stays over the picture.
    private static let noteTime: TimeInterval = 5

    /// Reads the pointer's motion while it is taken.
    private var motionMonitor: Any?
    /// Counts the lines shown, so that an older one's time does not take a newer one away.
    private var noteNumber = 0

    init(session: ScreenSession) {
        self.session = session
        let device = MTLCreateSystemDefaultDevice()
        self.metalLayer = device.map { _ in CAMetalLayer() }
        super.init(frame: .zero)
        let root = CALayer()
        root.backgroundColor = NSColor.black.cgColor
        root.isOpaque = true
        if let metalLayer, let device {
            MetalScreenPresenter.configure(layer: metalLayer, device: device)
            metalLayer.autoresizingMask = [.layerWidthSizable, .layerHeightSizable]
            root.addSublayer(metalLayer)
        } else {
            pictureLayer.backgroundColor = NSColor.black.cgColor
            pictureLayer.contentsGravity = .resizeAspect
            pictureLayer.isOpaque = true
            pictureLayer.autoresizingMask = [.layerWidthSizable, .layerHeightSizable]
            // No fades or slides between frames or on resize.
            pictureLayer.actions = ["contents": NSNull(), "bounds": NSNull(), "position": NSNull()]
            root.addSublayer(pictureLayer)
        }
        layer = root
        wantsLayer = true
        layerContentsRedrawPolicy = .never
        setAccessibilityElement(true)
        setAccessibilityRole(.image)
        setAccessibilityLabel(String(localized: "Screen of \(session.machineName)"))
        if let metalLayer {
            session.addMetalWindowTarget(presenterID, layer: metalLayer, drawableSize: currentDrawableSize())
        } else {
            session.addWindowTarget(presenterID, layer: pictureLayer) { [weak self] in
                DispatchQueue.main.async { self?.wakeDisplayLink() }
            }
        }
        session.togglePointer = { [weak self] in self?.togglePointer() }
        registerForDraggedTypes([.fileURL])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("not used from a nib")
    }

    /// Whether `window` is a screen window of `session`'s machine.
    static func shows(_ session: ScreenSession, in window: NSWindow?) -> Bool {
        func found(in view: NSView) -> Bool {
            (view as? ScreenView)?.session === session || view.subviews.contains(where: found)
        }
        return window?.contentView.map(found) ?? false
    }

    override var isFlipped: Bool { true }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation {
        guard onDropFiles != nil, !droppedFileURLs(from: sender.draggingPasteboard).isEmpty else {
            return []
        }
        return .copy
    }

    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        let urls = droppedFileURLs(from: sender.draggingPasteboard)
        guard !urls.isEmpty, let onDropFiles else { return false }
        onDropFiles(urls)
        return true
    }

    private func droppedFileURLs(from pasteboard: NSPasteboard) -> [URL] {
        let options: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        return (pasteboard.readObjects(forClasses: [NSURL.self], options: options) as? [URL] ?? [])
            .filter(\.isFileURL)
    }

    // MARK: Window, display link and scale

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        displayLink?.invalidate()
        displayLink = nil
        windowObservers.forEach(NotificationCenter.default.removeObserver)
        windowObservers = []
        watch?.stop()
        watch = nil
        guard let window else {
            pointerInside = false
            liveResizing = false
            restoreHostCursorIfHidden()
            releaseKeyboard()
            return
        }
        configureDisplayLink()
        watch = ScreenWindowWatch(window: window) { [weak self] in
            guard let self else { return "gone" }
            let picture = self.session.pictureSize.map { "\($0.width)x\($0.height)" } ?? "none"
            return "captured \(self.session.captured), pointer taken \(self.session.pointerTaken), picture \(picture), state \(self.session.state)"
        }
        observe(window, NSWindow.didBecomeKeyNotification) { view in
            view.watch?.note("window became key")
            // What was copied on the Mac meanwhile is the guest's to paste as soon as the person is here.
            view.session.shareClipboard()
            if let window = view.window {
                let point = view.convert(window.mouseLocationOutsideOfEventStream, from: nil)
                view.pointerInside = view.bounds.contains(point)
            }
            view.updateCursor()
        }
        observe(window, NSWindow.didResignKeyNotification) { view in
            view.watch?.note("window resigned key")
            view.releaseKeyboard()
            view.updateCursor()
        }
        observe(window, NSWindow.willStartLiveResizeNotification) { view in
            view.liveResizing = true
            view.updateCursor()
        }
        observe(window, NSWindow.didEndLiveResizeNotification) { view in
            view.liveResizing = false
            view.updateCursor()
            view.tellSize()
        }
        observe(window, NSWindow.didChangeScreenNotification) { view in
            view.configureDisplayLink()
            view.tellSizeAgain()
        }
        observe(window, NSWindow.didEnterFullScreenNotification) { view in
            view.tellSize()
        }
        observe(window, NSWindow.didExitFullScreenNotification) { view in
            view.tellSize()
        }
        viewDidChangeBackingProperties()
        DispatchQueue.main.async { [weak self] in self?.tellSize() }
    }

    private func observe(
        _ window: NSWindow,
        _ name: Notification.Name,
        action: @escaping @MainActor @Sendable (ScreenView) -> Void
    ) {
        windowObservers.append(NotificationCenter.default.addObserver(
            forName: name, object: window, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                action(self)
            }
        })
    }

    private func screenMaximumFramesPerSecond() -> Int {
        WantedScreen.clampedRefreshHz(
            window?.screen?.maximumFramesPerSecond ?? NSScreen.main?.maximumFramesPerSecond ?? WantedScreen.defaultRefreshHz
        )
    }

    private func configureDisplayLink() {
        displayLink?.invalidate()
        displayLink = nil
        guard window != nil, metalLayer == nil else { return }
        let link = displayLink(target: self, selector: #selector(refresh(_:)))
        let maxHz = Float(screenMaximumFramesPerSecond())
        link.preferredFrameRateRange = CAFrameRateRange(minimum: maxHz, maximum: maxHz, preferred: maxHz)
        link.isPaused = false
        link.add(to: .main, forMode: .common)
        displayLink = link
    }

    private func wakeDisplayLink() {
        displayLink?.isPaused = false
    }

    private func currentDrawableSize() -> CGSize {
        guard bounds.width > 0, bounds.height > 0 else { return .zero }
        let scale = window?.backingScaleFactor ?? 2
        return CGSize(
            width: max(1, (bounds.width * scale).rounded()),
            height: max(1, (bounds.height * scale).rounded())
        )
    }

    /// Forgets what was told, so the next call tells it again.
    func tellSizeAgain() {
        told = .zero
        toldRefreshHz = 0
        toldScale = 0
        DispatchQueue.main.async { [weak self] in self?.tellSize() }
    }

    /// Tells the size if it is not the one last told. A drag is not followed step by step: the
    /// last picture is stretched while it goes, and the machine is told when it stops.
    func tellSize() {
        let refreshHz = screenMaximumFramesPerSecond()
        let scale = window?.backingScaleFactor ?? 2
        guard bounds.width > 0, bounds.height > 0,
              bounds.size != told || refreshHz != toldRefreshHz || scale != toldScale
        else { return }
        told = bounds.size
        toldRefreshHz = refreshHz
        toldScale = scale
        onSizeSettled?(bounds.size, refreshHz, scale)
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateLayerGeometry()
    }

    override func layout() {
        super.layout()
        updateLayerGeometry()
    }

    private func updateLayerGeometry() {
        let scale = window?.backingScaleFactor ?? 2
        let drawableSize = currentDrawableSize()
        layer?.contentsScale = scale
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        if let metalLayer {
            metalLayer.frame = bounds
            metalLayer.contentsScale = scale
            if drawableSize.width >= 1, drawableSize.height >= 1 {
                metalLayer.drawableSize = drawableSize
            }
        } else {
            pictureLayer.frame = bounds
            pictureLayer.contentsScale = scale
        }
        CATransaction.commit()
        if metalLayer != nil, drawableSize.width >= 1, drawableSize.height >= 1 {
            session.updateMetalDrawableSize(presenterID, drawableSize: drawableSize)
        }
    }

    @objc private func refresh(_ link: CADisplayLink) {
        session.releaseLeaving()
        link.isPaused = true
        syncWithSession()
    }

    func syncWithSession() {
        if session.pictureSize?.width != lastPictureSize?.width || session.pictureSize?.height != lastPictureSize?.height {
            lastPictureSize = session.pictureSize
            watch?.note("picture size \(lastPictureSize.map { "\($0.width)x\($0.height)" } ?? "none")")
        }
        if session.state == .showing && pointerInside {
            updateCursor()
        }
        // A machine that went away has no mouse any more, and nobody is left to hold a pointer for.
        if session.pointerTaken, session.input?.hasMouse != true { givePointerBack() }
    }

    /// Stops the display link; the session is stopped by the window.
    func dismantle() {
        givePointerBack()
        session.togglePointer = nil
        displayLink?.invalidate()
        displayLink = nil
        windowObservers.forEach(NotificationCenter.default.removeObserver)
        windowObservers = []
        watch?.stop()
        watch = nil
        restoreHostCursorIfHidden()
        session.removeWindowTarget(presenterID)
    }

    // MARK: Capture

    override var acceptsFirstResponder: Bool { session.captured }

    private func captureKeyboard() {
        guard session.input != nil, !session.captured else { return }
        session.captured = true
        watch?.note("keyboard captured")
        window?.makeFirstResponder(self)
    }

    private func releaseKeyboard(resigning: Bool = false) {
        // The pointer goes with the keyboard: one way out for both.
        givePointerBack()
        guard session.captured else { return }
        session.captured = false
        watch?.note("keyboard released")
        session.input?.releaseAll()
        if !resigning, window?.firstResponder === self {
            window?.makeFirstResponder(nil)
        }
    }

    override func resignFirstResponder() -> Bool {
        releaseKeyboard(resigning: true)
        return true
    }

    // MARK: Pointer for games

    /// The menu's entry and its key: takes the pointer, or gives it back.
    func togglePointer() {
        if session.pointerTaken { givePointerBack() } else { takePointer() }
    }

    private func takePointer() {
        guard !session.pointerTaken, let window, window.isKeyWindow, let input = session.input else { return }
        guard input.takePointer(true) else {
            note(String(localized: "\(session.machineName) has no mouse for games. A machine started before the app could give it one gets it when it is next started."))
            return
        }
        captureKeyboard()
        // The Mac's pointer goes to the middle of the picture and stays there unseen, so every
        // click lands in this view whatever the hand does. Quartz counts from the top of the
        // first screen, AppKit from its bottom.
        let middle = window.convertPoint(toScreen: convert(CGPoint(x: bounds.midX, y: bounds.midY), to: nil))
        if let first = NSScreen.screens.first {
            CGWarpMouseCursorPosition(CGPoint(x: middle.x, y: first.frame.maxY - middle.y))
        }
        CGAssociateMouseAndMouseCursorPosition(0)
        NSCursor.hide()
        // With the pointer held, motion comes as how far the hand moved and nothing else.
        motionMonitor = NSEvent.addLocalMonitorForEvents(
            matching: [.mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged]
        ) { [weak self] event in
            guard let self, self.session.pointerTaken else { return event }
            self.session.input?.motion(dx: event.deltaX, dy: event.deltaY)
            return nil
        }
        session.pointerTaken = true
        note(String(localized: "\(session.machineName) has the pointer · tap \(Self.releaseSymbols) or \(Self.pointerSymbols) gives it back"))
    }

    /// Gives the Mac its pointer back, where it was held. Safe to call when it is not taken.
    private func givePointerBack() {
        guard session.pointerTaken else { return }
        session.pointerTaken = false
        _ = session.input?.takePointer(false)
        if let motionMonitor { NSEvent.removeMonitor(motionMonitor) }
        motionMonitor = nil
        CGAssociateMouseAndMouseCursorPosition(1)
        NSCursor.unhide()
        note(nil)
    }

    /// Shows a line over the picture for a few seconds, or takes the one there away.
    private func note(_ text: String?) {
        noteNumber += 1
        session.pointerNote = text
        guard text != nil else { return }
        let number = noteNumber
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.noteTime) { [weak self] in
            guard let self, self.noteNumber == number else { return }
            self.session.pointerNote = nil
        }
    }

    // MARK: Pointer

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(
            rect: .zero,
            options: [.mouseEnteredAndExited, .mouseMoved, .cursorUpdate, .activeInKeyWindow, .inVisibleRect],
            owner: self))
    }

    private func cursorAppearance(at windowPoint: CGPoint? = nil) -> ScreenCursor.CursorAppearance {
        let localPoint = windowPoint.map { convert($0, from: nil) }
            ?? window.map { convert($0.mouseLocationOutsideOfEventStream, from: nil) }
            ?? CGPoint(x: -1, y: -1)
        return ScreenCursor.appearance(
            hasHardwareCursor: session.hasHardwareCursor,
            hardwareCursorShown: session.hardwareCursorShown,
            guestDrawsCursor: session.guestDrawsCursor,
            showing: session.state == .showing,
            keyWindow: window?.isKeyWindow == true,
            liveResizing: liveResizing,
            pointerInside: pointerInside,
            fullScreen: window?.styleMask.contains(.fullScreen) == true,
            point: localPoint,
            viewSize: bounds.size,
            pictureSize: session.pictureSize
        )
    }

    private func resolvedGuestCursor() -> NSCursor {
        guard let glyph = session.hardwareCursorGlyph, let pictureSize = session.pictureSize else {
            return .arrow
        }
        let rect = ScreenCursor.pictureRect(in: bounds.size, pictureSize: pictureSize)
        let scale = pictureSize.width > 0 && rect.width > 0 ? rect.width / CGFloat(pictureSize.width) : 1
        if cachedGuestCursorGlyph != glyph || abs(cachedGuestCursorScale - scale) > 0.001 || cachedGuestCursor == nil {
            cachedGuestCursorGlyph = glyph
            cachedGuestCursorScale = scale
            cachedGuestCursor = ScreenCursor.makeCursor(from: glyph, pointScale: scale)
        }
        return cachedGuestCursor ?? .arrow
    }

    private func updateCursor(at windowPoint: CGPoint? = nil) {
        let desired = cursorAppearance(at: windowPoint)
        switch desired {
        case .hidden:
            if activeCursorAppearance != .hidden {
                Self.hiddenCursor.set()
                activeCursorAppearance = .hidden
            }
        case .guestHardware:
            let cursor = resolvedGuestCursor()
            cursor.set()
            activeCursorAppearance = .guestHardware
        case .systemDefault:
            restoreHostCursorIfHidden()
        }
    }

    private func restoreHostCursorIfHidden() {
        guard activeCursorAppearance != .systemDefault else { return }
        NSCursor.arrow.set()
        activeCursorAppearance = .systemDefault
    }

    override func mouseEntered(with event: NSEvent) {
        pointerInside = true
        updateCursor(at: event.locationInWindow)
    }

    override func mouseExited(with event: NSEvent) {
        pointerInside = false
        updateCursor()
    }

    override func cursorUpdate(with event: NSEvent) {
        let desired = cursorAppearance(at: event.locationInWindow)
        switch desired {
        case .hidden:
            Self.hiddenCursor.set()
            activeCursorAppearance = .hidden
        case .guestHardware:
            resolvedGuestCursor().set()
            activeCursorAppearance = .guestHardware
        case .systemDefault:
            restoreHostCursorIfHidden()
            super.cursorUpdate(with: event)
        }
    }

    /// The tablet follows the Mac's pointer over the picture, captured or not. Not while the
    /// pointer is taken: it stands still then, and its motion goes to the mouse.
    private func movePointer(_ event: NSEvent) {
        updateCursor(at: event.locationInWindow)
        guard !session.pointerTaken, let input = session.input, let size = session.pictureSize else { return }
        let point = convert(event.locationInWindow, from: nil)
        input.pointer(x: point.x, y: point.y, viewSize: bounds.size, pictureWidth: size.width, pictureHeight: size.height)
    }

    private func press(_ event: NSEvent, down: Bool) {
        movePointer(event)
        guard session.captured else { return }
        session.input?.button(event.buttonNumber, down: down)
    }

    override func mouseMoved(with event: NSEvent) { movePointer(event) }
    override func mouseDragged(with event: NSEvent) { movePointer(event) }
    override func rightMouseDragged(with event: NSEvent) { movePointer(event) }
    override func otherMouseDragged(with event: NSEvent) { movePointer(event) }

    override func mouseDown(with event: NSEvent) {
        watch?.note("click \(event.clickCount) at \(Int(event.locationInWindow.x)),\(Int(event.locationInWindow.y)), \(session.captured ? "to the guest" : "captures")")
        // The click that captures is the Mac's, not the guest's.
        if !session.captured {
            captureKeyboard()
            movePointer(event)
            return
        }
        press(event, down: true)
    }

    override func mouseUp(with event: NSEvent) { press(event, down: false) }
    override func rightMouseDown(with event: NSEvent) { press(event, down: true) }
    override func rightMouseUp(with event: NSEvent) { press(event, down: false) }
    override func otherMouseDown(with event: NSEvent) { press(event, down: true) }
    override func otherMouseUp(with event: NSEvent) { press(event, down: false) }

    override func scrollWheel(with event: NSEvent) {
        guard session.captured else { return super.scrollWheel(with: event) }
        session.input?.scroll(
            dx: event.scrollingDeltaX, dy: event.scrollingDeltaY, precise: event.hasPreciseScrollingDeltas,
            gesture: Self.scrollGesture(of: event))
    }

    /// Where `event` falls in a trackpad scroll: 1 as the fingers come down, 2 as the gesture
    /// or its momentum ends, 0 between. A mouse wheel has no phases and is always 0.
    private static func scrollGesture(of event: NSEvent) -> UInt32 {
        if event.phase.contains(.began) || event.phase.contains(.mayBegin) { return 1 }
        let over: NSEvent.Phase = [.ended, .cancelled]
        if !event.phase.isDisjoint(with: over) || !event.momentumPhase.isDisjoint(with: over) { return 2 }
        return 0
    }

    // MARK: Keys

    override func keyDown(with event: NSEvent) {
        guard session.captured else { return super.keyDown(with: event) }
        releaseChord.keyDown()
        if !event.isARepeat { session.input?.key(event.keyCode, down: true) }
    }

    override func keyUp(with event: NSEvent) {
        guard session.captured else { return super.keyUp(with: event) }
        session.input?.key(event.keyCode, down: false)
    }

    override func flagsChanged(with event: NSEvent) {
        guard session.captured else { return super.flagsChanged(with: event) }
        // Control and Option reach the guest while held; letting go of them as a tap ends here.
        // releaseKeyboard lets go of everything the guest was told is held, those two included.
        if releaseChord.modifiersChanged(event.modifierFlags) {
            releaseKeyboard()
            return
        }
        let flag = Self.modifierFlag(forKey: event.keyCode)
        if flag == .command, !ScreenPrefs.shortcutsOnFocus(), !session.pointerTaken {
            return
        }
        session.input?.modifier(event.keyCode, flagOn: event.modifierFlags.contains(flag))
    }

    /// While captured, ⌘ shortcuts go to the guest too (⌘ is its Windows key), except ⌃⌘F,
    /// which stays the Mac's full screen, and ⌃⌘G, which takes the pointer and gives it back.
    /// AppKit sends no key-up for a key pressed with ⌘, so the guest gets each one as a press
    /// and a release at once.
    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard session.captured, window?.firstResponder === self, event.type == .keyDown else {
            return super.performKeyEquivalent(with: event)
        }
        let modifiers = event.modifierFlags.intersection([.control, .option, .command, .shift])
        if modifiers == [.control, .command],
           let key = event.charactersIgnoringModifiers?.lowercased(), key == "f" || key == Self.pointerKey {
            return super.performKeyEquivalent(with: event)
        }
        if !ScreenPrefs.shortcutsOnFocus(), !session.pointerTaken, modifiers.contains(.command) {
            return super.performKeyEquivalent(with: event)
        }
        session.input?.key(event.keyCode, down: true)
        session.input?.key(event.keyCode, down: false)
        return true
    }

    /// The kind of modifier a modifier key sets, by macOS key code.
    private static func modifierFlag(forKey code: UInt16) -> NSEvent.ModifierFlags {
        switch code {
        case 0x38, 0x3C: .shift
        case 0x3B, 0x3E: .control
        case 0x3A, 0x3D: .option
        case 0x37, 0x36: .command
        case 0x39: .capsLock
        default: .function
        }
    }
}

/// The screen view in SwiftUI.
struct ScreenViewRepresentable: NSViewRepresentable {
    let session: ScreenSession
    var onSizeSettled: ((CGSize, Int, CGFloat) -> Void)?
    var onDropFiles: (([URL]) -> Void)?
    /// Changes when the screen preferences do, so the size is told again with the new choice.
    var stamp = 0

    func makeNSView(context: Context) -> ScreenView {
        let view = ScreenView(session: session)
        view.onSizeSettled = onSizeSettled
        view.onDropFiles = onDropFiles
        return view
    }

    func updateNSView(_ view: ScreenView, context: Context) {
        _ = (session.state, session.pictureSize, session.hardwareCursorGlyph, session.hardwareCursorShown)
        view.onSizeSettled = onSizeSettled
        view.onDropFiles = onDropFiles
        view.syncWithSession()
        if view.stamp != stamp {
            view.stamp = stamp
            view.tellSizeAgain()
        }
    }

    static func dismantleNSView(_ view: ScreenView, coordinator: ()) {
        view.dismantle()
    }
}
