// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI

/// Confirmation sheet for reinstalling an existing stopped machine in place (`Start Over`).
struct StartOverSheet: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @Environment(\.dismiss) private var dismiss

    @State private var guest: InstallGuest
    @State private var desktop = LinuxDesktop.gnome
    @State private var installer = ""
    @State private var customAccount = ""
    @State private var customPassword = ""
    @State private var enableRDP = false
    @State private var enableSSH = false
    @State private var starting = false
    @State private var problem: String?

    init(machine: Machine) {
        self.machine = machine
        let initial: InstallGuest = if machine.kind == "windows" {
            .windows
        } else {
            InstallGuest.lastLinux
        }
        _guest = State(initialValue: initial)
    }

    private var canStart: Bool {
        !starting && (guest != .windows || !installer.isEmpty)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            VStack(alignment: .leading, spacing: 6) {
                Text("Start Over \"\(machine.name)\"?").font(.title2.weight(.semibold))
                Text("This erases the machine's virtual disk and all snapshots, then installs a fresh system under the same name.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Form {
                if guest == .windows {
                    LabeledContent("Installer") {
                        HStack {
                            Text(installer.isEmpty ? "Choose the Windows 11 ARM .iso" : URL(filePath: installer).lastPathComponent)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Button("Choose…", action: chooseInstaller)
                        }
                    }
                } else {
                    Picker("System", selection: $guest) {
                        ForEach(InstallGuest.linux) { Text($0.release).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    Picker("Desktop", selection: $desktop) {
                        ForEach(LinuxDesktop.allCases) { Text($0.title).tag($0) }
                    }
                    .pickerStyle(.segmented)
                }
                TextField("Username (optional)", text: $customAccount)
                SecureField("Password (blank = generated)", text: $customPassword)
                if guest == .windows {
                    Toggle("Remote Desktop (RDP)", isOn: $enableRDP)
                }
                Toggle("SSH", isOn: $enableSSH)
            }
            .formStyle(.grouped)
            .scrollDisabled(true)

            if let problem {
                Label(problem, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack {
                if starting { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Start Over", role: .destructive, action: startOver)
                    .buttonStyle(.borderedProminent)
                    .tint(.red)
                    .disabled(!canStart)
            }
        }
        .padding(24)
        .frame(width: 520)
    }

    private func chooseInstaller() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowedContentTypes = [.init(filenameExtension: "iso")].compactMap { $0 }
        panel.message = String(localized: "Choose the Windows 11 ARM installer (.iso)")
        if panel.runModal() == .OK, let url = panel.url { installer = url.path(percentEncoded: false) }
    }

    private func startOver() {
        starting = true
        problem = nil
        let account = customAccount.trimmingCharacters(in: .whitespaces)
        let password = customPassword.isEmpty ? nil : customPassword
        Task {
            let error = await library.startOver(
                machine: machine,
                guest: guest,
                file: guest == .windows ? installer : nil,
                desktop: guest.isLinux ? desktop.rawValue : nil,
                account: account.isEmpty ? nil : account,
                customPassword: password,
                remoteDesktop: guest == .windows && enableRDP,
                ssh: enableSSH)
            starting = false
            if let error {
                problem = error
            } else {
                dismiss()
            }
        }
    }
}
