// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import os
import SwiftUI

/// A machine's screen window, one per machine, named by the machine's folder.
struct ScreenWindow: View {
    static let windowID = "screen"

    let machineID: String
    @Environment(Library.self) private var library

    var body: some View {
        Group {
            if let machine = library.machines.first(where: { $0.id == machineID }), machine.frames != nil {
                ScreenContent(machine: machine)
                    .id(machineID)
            } else {
                ContentUnavailableView("No Screen", systemImage: "display.trianglebadge.exclamationmark")
            }
        }
        .onAppear {
            // A window brought back at launch may open before the library has looked.
            if library.machines.isEmpty { library.reload() }
        }
    }
}

/// The picture filling the window under a normal title bar, with the machine's state in the title,
/// the keyboard hint, Send Keys, the pointer for games, full screen and Shut Down in the toolbar.
/// Nothing else takes room from the picture: no footer, no bars.
private struct ScreenContent: View {
    let machine: Machine
    @State private var session: ScreenSession
    @Environment(Library.self) private var library
    @Environment(\.openWindow) private var openWindow
    @AppStorage(SettingsKey.showScreenStatistics) private var showStatistics = false
    @AppStorage(ScreenPrefs.fullscreenMonitorKey) private var fullscreenMonitor = ""
    @AppStorage private var follows: Bool
    @AppStorage private var sharp: Bool
    @AppStorage private var opensFullscreen: Bool
    @AppStorage private var hideBar: Bool
    @AppStorage private var fixedResolution: String
    @AppStorage private var fixedRefreshHz: Int
    /// The size, refresh rate, and scale the window's picture area last settled at.
    private struct SettledScreen {
        let points: CGSize
        let refreshHz: Int
        let backingScale: CGFloat
    }

    /// The size the window's picture area last settled at, in points.
    @State private var settled: SettledScreen?
    /// Whether the core did not take the last size given it. Said quietly in the subtitle, and
    /// cleared when a later size is taken.
    @State private var sizeNotTaken = false
    /// How long the window has had no picture, counted while it waits for one.
    @State private var secondsWithoutPicture = 0
    @State private var hostWindow: NSWindow?
    @State private var didAutoFullscreen = false
    @State private var barHovered = false
    @State private var dropNotice: String?
    @State private var dropNoticeSeq = 0
    private let log = Logger(subsystem: "com.ruxn.guesthouse", category: "screen-window")

    init(machine: Machine) {
        self.machine = machine
        // The session is the machine's one; a preview may be using it already.
        _session = State(initialValue: Library.shared.screenSession(for: machine)
            ?? ScreenSession(machine: machine, service: ""))
        _follows = AppStorage(wrappedValue: true, ScreenPrefs.followsKey(machine.id))
        _sharp = AppStorage(wrappedValue: true, ScreenPrefs.sharpKey(machine.id))
        _opensFullscreen = AppStorage(wrappedValue: false, ScreenPrefs.opensFullscreenKey(machine.id))
        _hideBar = AppStorage(wrappedValue: false, ScreenPrefs.hideBarKey(machine.id))
        _fixedResolution = AppStorage(wrappedValue: WantedScreen.defaultResolution, ScreenPrefs.fixedResolutionKey(machine.id))
        _fixedRefreshHz = AppStorage(wrappedValue: WantedScreen.defaultRefreshHz, ScreenPrefs.fixedRefreshHzKey(machine.id))
    }

    private var status: MachineStatus { library.status(of: machine) }
    private var share: ShareStatus { library.agent.share(of: machine) }

    private var dropHandler: (([URL]) -> Void)? {
        guard machine.guestAgent != nil, status.isAlive else { return nil }
        return { urls in handleDropFiles(urls) }
    }

    private var screenSurface: some View {
        ScreenViewRepresentable(
            session: session,
            onSizeSettled: sizeSettled,
            onDropFiles: dropHandler,
            stamp: (follows ? 1 : 0) + (sharp ? 2 : 0)
        )
        .background(WindowAccessor { window in
            if hostWindow !== window { hostWindow = window }
        })
        .overlay {
            if session.state == .waiting { emptyScreen }
        }
        .overlay(alignment: .topLeading) {
            if showStatistics { ScreenStatisticsOverlay(session: session) }
        }
        // Over the picture, as full screen has no toolbar to say it in.
        .overlay(alignment: .top) {
            if let note = session.pointerNote { PointerNote(text: note) }
        }
        .overlay(alignment: .top) {
            if hideBar {
                Color.clear
                    .frame(height: 16)
                    .frame(maxWidth: .infinity)
                    .contentShape(Rectangle())
                    .onHover { barHovered = $0 }
            }
        }
        .overlay(alignment: .bottomTrailing) {
            if share.state == .listening, let viewer = share.viewer {
                ViewerPill(text: String(localized: "\(viewer) is viewing"))
            }
        }
        .overlay(alignment: .bottom) {
            if let dropNotice {
                PointerNote(text: dropNotice)
            }
        }
    }

    var body: some View {
        screenSurface
            .frame(minWidth: 320, minHeight: 180)
            // A window opened while the machine starts settles before its graphics process can
            // take a size, so the size is given again once the first picture comes.
            .onChange(of: session.state) { _, state in
                if state == .showing {
                    if let settled {
                        sizeSettled(settled.points, refreshHz: settled.refreshHz, backingScale: settled.backingScale)
                    } else if !follows {
                        sendFixedSize()
                    }
                    if opensFullscreen && !didAutoFullscreen {
                        didAutoFullscreen = true
                        if hostWindow?.styleMask.contains(.fullScreen) != true {
                            toggleFullscreen()
                        }
                    }
                }
            }
            .onChange(of: fixedResolution) { _, _ in if !follows && session.state == .showing { sendFixedSize() } }
            .onChange(of: fixedRefreshHz) { _, _ in if !follows && session.state == .showing { sendFixedSize() } }
            .onChange(of: sharp) { _, _ in if !follows && session.state == .showing { sendFixedSize() } }
            .onChange(of: follows) { _, isFollowing in
                if !isFollowing && session.state == .showing { sendFixedSize() }
            }
            // The count starts again when the machine or the picture changes, so a machine that
            // has just come up is not blamed for the time it spent starting.
            .task(id: "\(session.state)|\(status.state)") {
                secondsWithoutPicture = 0
                while !Task.isCancelled, session.state == .waiting {
                    try? await Task.sleep(for: .seconds(1))
                    secondsWithoutPicture += 1
                }
            }
            .focusedSceneValue(\.screenSession, session)
            .navigationTitle(machine.name)
            .navigationSubtitle(subtitle)
            .toolbar { ScreenToolbar(machine: machine, session: session, fullscreenMonitor: $fullscreenMonitor, onToggleFullscreen: toggleFullscreen) }
            .toolbarVisibility(hideBar && !barHovered ? .hidden : .visible, for: .windowToolbar)
            .requestProblemAlert(from: machine.id)
    }

    /// Why there is no picture, and the action that fits.
    private var emptyScreen: some View {
        let empty = ScreenStatus.emptyScreen(
            name: machine.name, state: status, refusedReason: session.refusedReason,
            secondsWithoutPicture: secondsWithoutPicture)
        return VStack(spacing: 14) {
            Text(empty.message)
                .font(.title3)
                .multilineTextAlignment(.center)
                .foregroundStyle(.white.opacity(0.6))
            switch empty.action {
            case .start:
                Button("Start") { startFromScreen() }
                    .disabled(!canStart)
            case .reportProblem:
                Button("Report a Problem…") { reportFromScreen() }
            case nil:
                EmptyView()
            }
        }
        .padding(24)
    }

    private var canStart: Bool {
        Rules.canStart(
            startable: machine.startable, problem: library.startPlan(for: machine).problem != nil,
            agentConnected: library.agent.connected, state: status.state)
    }

    /// Start's messages (not enough memory, and so on) are sheets of the library window, so it
    /// comes forward when one is put up.
    private func startFromScreen() {
        library.start(machine)
        if library.attention != nil { openWindow(id: LibraryView.windowID) }
    }

    /// The report sheet belongs to the library window too.
    private func reportFromScreen() {
        library.report(machine: machine, kind: .picture)
        openWindow(id: LibraryView.windowID)
    }

    /// "Running · 1180 × 696": the state, and the window's size when the screen follows it.
    private var subtitle: String {
        if !follows {
            let suffix = sizeNotTaken ? String(localized: " · size not taken") : ""
            return "\(status.title) · \(fixedResolution) @ \(fixedRefreshHz) Hz\(suffix)"
        }
        let size = settled.map { (width: Int($0.points.width), height: Int($0.points.height)) }
        return ScreenStatus.subtitle(state: status.title, size: size, sizeNotTaken: sizeNotTaken)
    }

    private func toggleFullscreen() {
        let window = hostWindow ?? NSApp.keyWindow
        if let window, !window.styleMask.contains(.fullScreen), !fullscreenMonitor.isEmpty,
           let target = NSScreen.screens.first(where: { $0.localizedName == fullscreenMonitor }),
           window.screen != target
        {
            let visible = target.visibleFrame
            let frame = window.frame
            let x = max(visible.minX, min(visible.midX - frame.width / 2, visible.maxX - frame.width))
            let y = max(visible.minY, min(visible.midY - frame.height / 2, visible.maxY - frame.height))
            window.setFrameOrigin(NSPoint(x: x, y: y))
        }
        window?.toggleFullScreen(nil)
    }

    /// A resize ended: work out the screen that fills the window and give it to the core.
    private func sizeSettled(_ points: CGSize, refreshHz: Int, backingScale: CGFloat) {
        settled = SettledScreen(points: points, refreshHz: refreshHz, backingScale: backingScale)
        guard follows else {
            sendFixedSize(backingScale: backingScale)
            return
        }
        // A display that is not Retina has no pixels to spare, so Sharp is Standard there.
        let retina = backingScale >= 2
        let wanted = WantedScreen.wanted(points: points, sharp: sharp && retina, refreshHz: refreshHz)
        sendWantedScreen(wanted)
    }

    private func sendFixedSize(backingScale: CGFloat? = nil) {
        let scale = backingScale ?? settled?.backingScale ?? (hostWindow?.backingScaleFactor ?? 2)
        let retina = scale >= 2
        guard let wanted = WantedScreen.fixed(resolution: fixedResolution, refreshHz: fixedRefreshHz, sharp: sharp && retina) else {
            return
        }
        sendWantedScreen(wanted)
    }

    private func sendWantedScreen(_ wanted: WantedScreen) {
        let id = machine.agentID
        // The core waits its turn (one size a second) and for the graphics process's answer.
        Task.detached {
            let problem = Core.setWantedScreen(machine: id, wanted)
            if let problem { log.error("The screen size was not taken: \(problem, privacy: .public)") }
            await MainActor.run { sizeNotTaken = problem != nil }
        }
    }

    private func handleDropFiles(_ urls: [URL]) {
        let paths = urls.map { $0.path(percentEncoded: false) }
        guard !paths.isEmpty else { return }
        let id = machine.agentID
        showDropNotice("Sending files to guest Desktop…")
        Task {
            let result = await Task.detached { Core.guestDropFiles(machine: id, paths: paths) }.value
            switch result {
            case .success(let report):
                showDropNotice(Phase4Text.dropSummary(sent: report.sent, bytes: report.bytes))
            case .failure(let error):
                showDropNotice(error.message)
            }
        }
    }

    private func showDropNotice(_ text: String) {
        dropNoticeSeq += 1
        let seq = dropNoticeSeq
        dropNotice = text
        Task {
            try? await Task.sleep(for: .seconds(4))
            if dropNoticeSeq == seq { dropNotice = nil }
        }
    }
}

private struct WindowAccessor: NSViewRepresentable {
    let onWindow: (NSWindow?) -> Void

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.async { onWindow(view.window) }
        return view
    }

    func updateNSView(_ view: NSView, context: Context) {
        DispatchQueue.main.async { onWindow(view.window) }
    }
}

/// The screen session of the window in front, for the Machine menu's pointer entry.
struct ScreenSessionKey: FocusedValueKey {
    typealias Value = ScreenSession
}

extension FocusedValues {
    var screenSession: ScreenSession? {
        get { self[ScreenSessionKey.self] }
        set { self[ScreenSessionKey.self] = newValue }
    }
}

/// How to get the pointer back, or why it was not taken, over the top of the picture. It takes
/// no clicks: with the pointer held they are the machine's.
private struct PointerNote: View {
    let text: String

    var body: some View {
        Text(text)
            .font(.callout.weight(.semibold))
            .foregroundStyle(.white)
            .padding(.horizontal, 14)
            .frame(minHeight: 30)
            .background(.black.opacity(0.82), in: Capsule())
            .padding(14)
            .allowsHitTesting(false)
    }
}

/// "Phone is viewing", over the picture's bottom right corner.
private struct ViewerPill: View {
    let text: String

    var body: some View {
        HStack(spacing: 7) {
            StateDot(color: .green, size: 7)
            Text(text)
        }
        .font(.caption)
        .foregroundStyle(.white)
        .padding(.horizontal, 10)
        .frame(height: 24)
        .background(.black.opacity(0.82), in: Capsule())
        .padding(12)
    }
}

/// The toolbar: whether the keyboard and the pointer are in the machine, Send Keys, the pointer for
/// games, full screen and Shut Down.
private struct ScreenToolbar: ToolbarContent {
    let machine: Machine
    let session: ScreenSession
    @Binding var fullscreenMonitor: String
    let onToggleFullscreen: () -> Void
    @Environment(Library.self) private var library

    var body: some ToolbarContent {
        ToolbarItem {
            if session.pointerTaken {
                Text("Keyboard and pointer are in \(MachineFormat.systemName(machine.kind)) · tap \(ScreenView.releaseSymbols) to give them back")
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 3)
                    .foregroundStyle(.white)
                    .background(.tint, in: Capsule())
            } else if session.captured {
                Text("Keyboard is in \(MachineFormat.systemName(machine.kind)) · tap \(ScreenView.releaseSymbols) to give it back")
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 3)
                    .foregroundStyle(.white)
                    .background(.tint, in: Capsule())
            }
        }
        ToolbarItem {
            Menu("Send Keys") {
                ForEach(SendKeys.menu(forKind: machine.kind)) { combination in
                    Button {
                        combination.send(to: session.input)
                    } label: {
                        Text("\(combination.title)  \(combination.symbols)")
                    }
                }
            }
            .disabled(session.input == nil)
            .help("Send a key combination that the Mac would keep for itself")
        }
        ToolbarItem {
            Button(session.pointerTaken ? "Give the Pointer Back" : "Take the Pointer", systemImage: "scope") {
                session.togglePointer?()
            }
            .disabled(session.input == nil)
            .help("Hold the pointer in the machine and send how it moves, for games (\(ScreenView.pointerSymbols))")
        }
        ToolbarItem {
            Menu {
                Button("Enter or Leave Full Screen (⌃⌘F)", action: onToggleFullscreen)
                Divider()
                Section("Full Screen Display") {
                    Picker("Full Screen Display", selection: $fullscreenMonitor) {
                        Text("Current Display").tag("")
                        ForEach(Array(NSScreen.screens.enumerated()), id: \.offset) { _, screen in
                            Text(screen.localizedName).tag(screen.localizedName)
                        }
                    }
                    .pickerStyle(.inline)
                }
            } label: {
                Label("Full Screen", systemImage: "arrow.up.left.and.arrow.down.right")
            } primaryAction: {
                onToggleFullscreen()
            }
            .help("Enter or leave full screen (⌃⌘F)")
        }
        ToolbarItem {
            Button("Shut Down", systemImage: "power") { library.shutDown(machine, fromScreen: machine.id) }
                .disabled(library.status(of: machine).state != "running")
                .help("Ask the guest to power off")
        }
    }
}

/// Only numbers the app has: frames a second shown and skipped, and the picture's size.
private struct ScreenStatisticsOverlay: View {
    let session: ScreenSession

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text("\(session.shownPerSecond) frames a second")
            if session.skippedPerSecond > 0 {
                Text("\(session.skippedPerSecond) skipped a second")
            }
            if let size = session.pictureSize {
                Text("\(String(size.width)) × \(String(size.height))")
            } else {
                Text("No picture")
            }
        }
        .font(.system(.caption, design: .monospaced))
        .foregroundStyle(.white)
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(.black.opacity(0.72), in: RoundedRectangle(cornerRadius: 8))
        .padding(14)
        .accessibilityElement(children: .combine)
    }
}
