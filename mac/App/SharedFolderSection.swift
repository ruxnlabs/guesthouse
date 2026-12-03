// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI

/// Per-machine shared folder configuration in Hardware settings.
struct SharedFolderSection: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @State private var problem: String?
    @State private var copiedAddress = false

    private var running: Bool { library.status(of: machine).isAlive }
    private var hasFolder: Bool { !(machine.sharedFolder ?? "").isEmpty }

    var body: some View {
        Section("Shared Folder") {
            LabeledContent("Folder") {
                HStack(spacing: 8) {
                    Text(SharedFolderText.displayFolder(machine.sharedFolder))
                        .foregroundStyle(hasFolder ? .primary : .secondary)
                        .truncationMode(.middle)
                        .lineLimit(1)
                        .help(machine.sharedFolder ?? "")
                    Button("Choose…", action: chooseFolder)
                        .disabled(running)
                    if hasFolder {
                        Button("Clear") { clearFolder() }
                            .disabled(running)
                    }
                }
            }
            if hasFolder {
                Toggle(isOn: Binding(
                    get: { machine.sharedFolderReadOnly },
                    set: { updateReadOnly($0) }
                )) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Read-only")
                        Text("The guest can open files here, but cannot change or delete them.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
                .disabled(running)
            }
            if let problem {
                Label(problem, systemImage: "exclamationmark.circle")
                    .font(.callout)
                    .foregroundStyle(.red)
            }
            if machine.kind == "windows", hasFolder, let address = machine.shareAddress {
                LabeledContent("Windows address") {
                    HStack(spacing: 8) {
                        Text(address)
                            .font(.callout.monospaced())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                        Button(copiedAddress ? "Copied" : "Copy") {
                            let board = NSPasteboard.general
                            board.clearContents()
                            board.setString(address, forType: .string)
                            copiedAddress = true
                        }
                    }
                }
            }
            Text(running
                ? "Shut down the machine to change its shared folder."
                : SharedFolderText.guestLocation(kind: machine.kind))
                .font(.callout)
                .foregroundStyle(.secondary)
        }
    }

    private func chooseFolder() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.message = "Choose a folder to share with \(machine.name)."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        let path = url.path(percentEncoded: false)
        if let check = Core.sharedFolderProblem(folder: path) {
            problem = check
            return
        }
        problem = library.setSharedFolder(machine, folder: path, readOnly: machine.sharedFolderReadOnly)
        copiedAddress = false
    }

    private func clearFolder() {
        problem = library.setSharedFolder(machine, folder: nil, readOnly: false)
        copiedAddress = false
    }

    private func updateReadOnly(_ readOnly: Bool) {
        problem = library.setSharedFolder(machine, folder: machine.sharedFolder, readOnly: readOnly)
    }
}
