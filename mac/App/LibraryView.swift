// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// The library window: machines in a sidebar, the chosen one on the right.
struct LibraryView: View {
    static let windowID = "library"

    @Environment(Library.self) private var library
    @Environment(\.openWindow) private var openWindow
    @State private var importing = false

    var body: some View {
        @Bindable var library = library
        NavigationSplitView {
            sidebar
                .navigationSplitViewColumnWidth(min: 210, ideal: 248, max: 320)
        } detail: {
            detail
        }
        .frame(minWidth: 900, minHeight: 560)
        .sheet(isPresented: $library.showingNewMachine) {
            NewMachineSheet()
        }
        .sheet(item: $library.installing) { InstallConfirmSheet(guest: $0) }
        .sheet(item: $library.attention) { ProblemSheet(problem: $0) }
        .sheet(item: $library.reporting) { ReportSheet(start: $0) }
        .onAppear {
            reload()
            if let gpu = Library.gpuProblem() { library.attention = gpu }
            openScreenFromLaunch()
        }
        .requestProblemAlert(from: nil)
        // Start opens the machine's screen once the machine is running.
        .onChange(of: library.screenToOpen) { _, id in
            guard let id else { return }
            library.screenToOpen = nil
            openWindow(id: ScreenWindow.windowID, value: id)
        }
        // Machines can still be made by hand, so look again whenever the app comes forward.
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            reload()
        }
    }

    private var sidebar: some View {
        @Bindable var library = library
        return List(selection: $library.selection) {
            Section("Machines") {
                if library.machines.isEmpty {
                    Text("No machines yet. The ones you add are listed here.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                ForEach(library.machines) { machine in
                    MachineRow(machine: machine, status: library.status(of: machine))
                        .tag(machine.id)
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            Menu {
                Button("Install Windows…") { library.installing = .windows }
                Button("Install Linux…") { library.installing = .lastLinux }
                Divider()
                Button("Use a Disk or Installer…") { library.showingNewMachine = true }
                Button("Import Machine…", action: importArchive)
                    .disabled(importing)
            } label: {
                HStack(spacing: 6) {
                    if importing { ProgressView().controlSize(.small) }
                    Label(importing ? "Importing…" : "New Machine", systemImage: "plus")
                }
                .frame(maxWidth: .infinity)
            }
            .controlSize(.large)
            .padding(12)
            .help("Add a machine")
        }
    }

    @ViewBuilder
    private var detail: some View {
        if let problem = library.problem {
            ContentUnavailableView(
                "Cannot Read Machines",
                systemImage: "exclamationmark.triangle",
                description: Text(problem)
            )
        } else if library.machines.isEmpty {
            WelcomeView()
        } else if let machine = library.machines.first(where: { $0.id == library.selection }) {
            MachineView(machine: machine)
                .id(machine.id)
        } else {
            ContentUnavailableView("No Machine Selected", systemImage: "sidebar.left")
        }
    }

    /// `--screen NAME` opens that machine's screen at launch.
    private func openScreenFromLaunch() {
        guard let name = LaunchOptions.screen else { return }
        if let machine = library.machines.first(where: { $0.name == name }), machine.frames != nil {
            openWindow(id: ScreenWindow.windowID, value: machine.id)
        } else {
            print("guesthouse: no machine called \(name) with a screen")
        }
    }

    private func reload() {
        library.reload()
        if library.selection == nil || !library.machines.contains(where: { $0.id == library.selection }) {
            library.selection = library.machines.first?.id
        }
    }

    private func importArchive() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.allowedContentTypes = [UTType(filenameExtension: "guesthouse")].compactMap { $0 }
        panel.message = "Choose a .guesthouse archive to import."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        let path = url.path(percentEncoded: false)
        let firmwareDir = Bundle.main.resourceURL?.appending(path: "qemu").path(percentEncoded: false)
        importing = true
        Task {
            let result = await Task.detached { Core.importMachine(archive: path, name: nil, firmwareDir: firmwareDir) }.value
            importing = false
            switch result {
            case .success(let newID):
                library.reload()
                library.selection = library.machines.first(where: { $0.agentID == newID })?.id
            case .failure(let error):
                library.requestProblem = error.message
            }
        }
    }
}

extension MachineStatus {
    /// Green running, amber on its way, red failed, grey stopped.
    var color: Color {
        switch state {
        case "running": .green
        case "starting", "stopping", "stopping_stalled": .orange
        case "failed": .red
        default: .gray
        }
    }
}
