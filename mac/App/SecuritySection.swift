// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Virtual TPM 2.0 (`swtpm`) and Secure Boot firmware configuration in HardwareTab.
struct SecuritySection: View {
    let machine: Machine
    @Environment(Library.self) private var library

    @State private var tpmEnabled = false
    @State private var secureBootEnabled = false
    @State private var status: SecurityStatus?
    @State private var notice: String?

    private var running: Bool { library.status(of: machine).isAlive }
    private var changed: Bool {
        tpmEnabled != machine.tpm || secureBootEnabled != machine.secureBoot
    }

    var body: some View {
        Section("Firmware & security") {
            Toggle(isOn: $tpmEnabled) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Virtual TPM 2.0 (swtpm)")
                    if let status, !status.swtpmAvailable {
                        Text("Requires swtpm (brew install swtpm) when starting the machine.")
                            .font(.callout).foregroundStyle(.orange)
                    } else {
                        Text("Stores persistent TPM state inside this machine's tpm/ folder.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
            }
            .disabled(running)

            Toggle(isOn: $secureBootEnabled) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Secure Boot firmware")
                    if let status, !status.secureBootFirmwareAvailable {
                        Text("Requires edk2-aarch64-secure-code.fd in the machine or QEMU firmware folder.")
                            .font(.callout).foregroundStyle(.orange)
                    } else {
                        Text("Uses Secure Boot-capable UEFI firmware without HVF EL3 emulation.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                    if let warn = status?.windowsTestsigningWarning, secureBootEnabled {
                        Text(warn).font(.caption).foregroundStyle(.orange)
                    }
                }
            }
            .disabled(running)

            LabeledContent {
                Button("Save Security") { save() }
                    .disabled(running || !changed)
            } label: {
                Text(notice ?? "Current: \(Phase5Text.securitySummary(tpm: machine.tpm, secureBoot: machine.secureBoot))")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
        .onAppear(perform: load)
        .onChange(of: machine.id) { _, _ in load() }
        .onChange(of: machine.tpm) { _, _ in tpmEnabled = machine.tpm }
        .onChange(of: machine.secureBoot) { _, _ in secureBootEnabled = machine.secureBoot }
    }

    private func load() {
        tpmEnabled = machine.tpm
        secureBootEnabled = machine.secureBoot
        let id = machine.agentID
        Task {
            status = try? await Task.detached { try Core.machineSecurityStatus(machine: id).get() }.value
        }
    }

    private func save() {
        notice = nil
        let id = machine.agentID
        let tpm = tpmEnabled
        let sb = secureBootEnabled
        Task {
            let err = await Task.detached { Core.machineSetSecurity(machine: id, tpm: tpm, secureBoot: sb) }.value
            if let err {
                notice = err
            } else {
                notice = "Saved security settings for next start."
                library.reload()
            }
        }
    }
}
