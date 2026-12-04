// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// About the machine: its name, system and how to sign in, then what to do if something is wrong,
/// then removing it, with the paths and internal names under a disclosure for those who look.
struct DetailsTab: View {
    let machine: Machine
    @Binding var dialogs: MachineDialogs
    @Environment(Library.self) private var library
    @State private var showingTechnical = false
    @State private var usage: DiskUsage?
    @State private var driver = DriverStatus.none
    @State private var reinstalling = false
    @State private var driverFailure: String?
    @State private var startingOver = false
    @State private var duplicating = false
    @State private var exporting = false
    @State private var backupProblem: String?
    private var graphics: GraphicsCounts? { library.graphics[machine.agentID] }
    private var running: Bool { library.status(of: machine).isAlive }

    var body: some View {
        VStack(spacing: 16) {
            Form {
                about
                if machine.startable {
                    startingSection
                    copiesAndBackupSection
                }
                GuestToolsSection(machine: machine)
                trouble
                Section {
                    LabeledContent {
                        Button("Delete…", role: .destructive) { dialogs.removing = true }
                            .disabled(!library.canRemove(machine))
                    } label: {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Delete this machine")
                            Text("Its disk and everything on it go to the Trash.").font(.callout).foregroundStyle(.secondary)
                        }
                    }
                }
                Section {
                    DisclosureGroup("Technical details", isExpanded: $showingTechnical) { technical }
                }
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
        }
        .frame(maxWidth: 760)
        .frame(maxWidth: .infinity)
        .task(id: machine.disk) { usage = DiskUsage.read(path: machine.disk) }
        .task(id: DriverRefreshKey(running: running, requests: library.driverRequests)) {
            driver = library.driverStatus(machine)
            if running, driver.isPending {
                await library.pollDriverStatus(for: machine, while: { $0.isPending }) { latest in
                    driver = latest
                }
            }
        }
        .sheet(isPresented: $startingOver) { StartOverSheet(machine: machine) }
        .sheet(isPresented: $duplicating) { DuplicateSheet(machine: machine) }
    }

    private var copiesAndBackupSection: some View {
        Section("Copies & Backup") {
            LabeledContent {
                Button("Duplicate…") { duplicating = true }
                    .disabled(running)
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Duplicate this machine")
                    Text("Makes an APFS clone you can change or discard independently.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            Toggle(isOn: Binding(
                get: { machine.throwaway },
                set: { library.setThrowaway(machine, on: $0) }
            )) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Throwaway mode")
                    Text(machine.deleteWhenStopped
                        ? "This temporary copy resets every start and deletes itself once its run stops."
                        : "Each start runs on disposable clones; disk changes are discarded on shut down.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            .disabled(running)
            LabeledContent {
                HStack(spacing: 8) {
                    if exporting { ProgressView().controlSize(.small) }
                    Button("Export…", action: exportMachine)
                        .disabled(running || exporting)
                }
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Export as a .guesthouse archive")
                    Text("Packages the disk, firmware settings, and hardware setup to move to another Mac.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            if let backupProblem {
                Label(backupProblem, systemImage: "exclamationmark.circle")
                    .font(.callout)
                    .foregroundStyle(.red)
            }
        }
    }

    private func exportMachine() {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = "\(machine.name).guesthouse"
        panel.allowedContentTypes = [UTType(filenameExtension: "guesthouse")].compactMap { $0 }
        panel.message = "Export \(machine.name) to a portable .guesthouse archive"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        exporting = true
        backupProblem = nil
        let id = machine.agentID
        let dest = url.path(percentEncoded: false)
        Task {
            let error = await Task.detached { Core.exportMachine(id: id, to: dest) }.value
            exporting = false
            backupProblem = error
        }
    }

    private var about: some View {
        Section("About this machine") {
            LabeledContent("Name") {
                HStack {
                    Text(machine.name)
                    Button("Rename") {
                        dialogs.newName = machine.name
                        dialogs.renaming = true
                    }
                }
            }
            LabeledContent("System", value: MachineFormat.kindDescription(machine.kind))
            if let install = library.install(of: machine), !install.account.isEmpty {
                GuestSignIn(machine: machine, account: install.account)
            }
            LabeledContent("Files") {
                HStack {
                    Text(usage.map { String(localized: "\(MachineFormat.fileSize($0.onDisk)) in Guesthouse's folder on this Mac") } ?? "—")
                    Button("Show in Finder") {
                        NSWorkspace.shared.activateFileViewerSelecting([URL(filePath: machine.folder)])
                    }
                }
            }
        }
    }

    private var startingSection: some View {
        Section("Starting") {
            Toggle(isOn: Binding(
                get: { machine.startWithPC },
                set: { library.setStartWithPC(machine, on: $0) }
            )) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Start when Guesthouse opens at login")
                    if !LoginItem.isOn {
                        Text("Turn on \"Open Guesthouse when you log in\" in Settings for this to run at sign-in.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    private var trouble: some View {
        Section("If something is wrong") {
            LabeledContent {
                Button("Send Report") { library.report(machine: machine, kind: .other) }
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Send a report")
                    Text("This machine's log and this Mac's model. You see it before it goes.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            LabeledContent {
                Button(driverOffer?.title ?? String(localized: "Reinstall Driver")) { reinstallDriver() }
                    .disabled(driverOffer?.enabled != true || reinstalling)
                    .help(driverOffer?.reason ?? "")
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Install the graphics driver again")
                    Text(driverHint).font(.callout).foregroundStyle(.secondary)
                }
            }
            LabeledContent("Show the log") {
                Button("Show Log") { showLog() }
            }
            if machine.startable {
                LabeledContent {
                    Button("Start Over…", role: .destructive) { startingOver = true }
                        .disabled(library.status(of: machine).isAlive || library.install(of: machine)?.state == "running")
                } label: {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Start over")
                        Text("Erases this machine's disk and snapshots and installs a fresh system.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var technical: some View {
        row("Folder", machine.folder)
        row("Identifier", machine.agentID)
        row("Disk image", machine.disk)
        row("Graphics", MachineFormat.graphicsTitle(machine.graphics))
        ForEach(Array(tools.enumerated()), id: \.offset) { _, tool in row(tool.title, tool.value) }
        if let frames = machine.frames { row("Screen name", frames) }
        if let qmp = machine.qmp { row("Input socket", qmp) }
        if machine.graphics == "guarded", let counts = graphics {
            row("Frames published", counts.published.formatted())
            row("Refused by the guard", counts.refused.formatted())
        }
    }

    /// Reinstall, or Install when the install left the driver out: the core's offer.
    private var driverOffer: DriverStatus.Offer? { driver.offer("reinstall") ?? driver.offer("install") }

    private var driverHint: String {
        if reinstalling { return String(localized: "Downloading and checking the driver…") }
        if let driverFailure { return driverFailure }
        if let message = driver.message, driver.pending != nil { return message }
        return driverOffer?.reason
            ?? String(localized: "Puts the newest driver in at the machine's next start. Nothing else in the machine is touched.")
    }

    // MARK: Actions

    private func reinstallDriver() {
        guard let action = driverOffer?.action else { return }
        reinstalling = true
        driverFailure = nil
        Task {
            driverFailure = await library.askForDriver(machine, action: action)
            reinstalling = false
            driver = library.driverStatus(machine)
            library.driverRequests += 1
        }
    }

    private func showLog() {
        let folder = URL(filePath: machine.folder)
        let log = ["serial.log", "qemu.log"].map { folder.appending(path: $0) }
            .first { FileManager.default.fileExists(atPath: $0.path) }
        NSWorkspace.shared.activateFileViewerSelecting([log ?? folder])
    }

    /// The programs this machine's start would run, as found now.
    private var tools: [(title: LocalizedStringKey, value: String)] {
        let setting = Library.qemuSetting
        func line(_ location: ToolLocation) -> String {
            switch location {
            case .found(let path, _, _): path
            case .missing(let sentence): sentence
            }
        }
        if machine.graphics == "qemu" {
            return [("QEMU", line(ToolLocation.find(.qemu, setting: setting)))]
        }
        return [
            ("QEMU with protected graphics", line(ToolLocation.find(.pvgQemu, setting: setting))),
            ("Graphics process", line(ToolLocation.find(.pvgHost))),
        ]
    }

    private func row(_ title: LocalizedStringKey, _ value: String) -> some View {
        LabeledContent(title) {
            Text(value).textSelection(.enabled).truncationMode(.middle)
        }
    }
}
