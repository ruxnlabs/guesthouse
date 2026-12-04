// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Guest agent tools on DetailsTab: ping & idle check, post-install Remote Desktop / SSH and guest
/// account changes, and (for Windows) Lean Windows and Defender scan exclusions.
struct GuestToolsSection: View {
    let machine: Machine
    @Environment(Library.self) private var library

    @State private var pingResult: String?
    @State private var idleSummary: IdleSummary?
    @State private var idleError: String?
    @State private var checkingIdle = false

    @State private var enableRDP = false
    @State private var enableSSH = false
    @State private var remoteNotice: String?

    @State private var accountAction = "password"
    @State private var accountName = ""
    @State private var accountPassword = ""
    @State private var accountNotice: String?

    @State private var leanStatus: LeanStatus?
    @State private var showLeanDetails = false
    @State private var applyingLean = false
    @State private var leanNotice: String?

    @State private var exclusionsText = ""
    @State private var exclusionsInfo = ""
    @State private var exclusionsNotice: String?

    private var isWindows: Bool { machine.kind == "windows" }
    private var running: Bool { library.status(of: machine).isAlive }
    private var hasGuestAgent: Bool { machine.guestAgent != nil }

    var body: some View {
        Group {
            if hasGuestAgent {
                guestAgentSection
                remoteAccessSection
                accountSection
                if isWindows {
                    leanSection
                    exclusionsSection
                }
            }
        }
        .onAppear(perform: syncFromMachine)
        .onChange(of: machine.id) { _, _ in syncFromMachine() }
    }

    private var guestAgentSection: some View {
        Section("Guest channel & activity") {
            LabeledContent {
                HStack(spacing: 8) {
                    Button("Ping Agent") { runPing() }.disabled(!running)
                    Button("Check Idle") { runIdle() }.disabled(!running || checkingIdle)
                    if checkingIdle { ProgressView().controlSize(.small) }
                }
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Guest agent (virtio-serial)")
                    Text(running
                        ? (pingResult ?? "Connected privately with no open network ports. Drag files onto the screen window to copy to the guest Desktop.")
                        : "Start the machine to ping the guest agent, send files, or check idle state.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            if let idleSummary {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Activity: \(Phase4Text.idleBadge(state: idleSummary.state)) — \(idleSummary.headline)")
                        .font(.callout.weight(.semibold))
                    ForEach(idleSummary.lines.filter { !$0.isEmpty }, id: \.self) { line in
                        Text(line).font(.caption).monospaced().foregroundStyle(.secondary)
                    }
                    Text(idleSummary.limits).font(.caption).foregroundStyle(.secondary)
                }
            } else if let idleError {
                Text(idleError).font(.callout).foregroundStyle(.red)
            }
        }
    }

    private var remoteAccessSection: some View {
        Section("Remote access inside the guest") {
            if isWindows {
                Toggle("Remote Desktop (RDP)", isOn: $enableRDP)
            }
            Toggle("SSH", isOn: $enableSSH)
            LabeledContent {
                Button("Apply") { saveRemoteAccess() }
            } label: {
                Text(remoteNotice ?? Phase4Text.remoteAccessSummary(isWindows: isWindows, rdp: machine.remoteDesktop, ssh: machine.ssh))
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    private var accountSection: some View {
        Section("Guest account") {
            Picker("Action", selection: $accountAction) {
                Text("Change Password").tag("password")
                Text("Create Local Account").tag("create")
            }
            .pickerStyle(.segmented)
            TextField("Account name", text: $accountName)
            SecureField("New password", text: $accountPassword)
            LabeledContent {
                Button(accountAction == "create" ? "Create Account" : "Change Password") {
                    submitAccount()
                }
                .disabled(!running || accountName.trimmingCharacters(in: .whitespaces).isEmpty || accountPassword.isEmpty)
            } label: {
                Text(accountNotice ?? "Runs over the local guest channel; passwords are never written to disk.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    private var leanSection: some View {
        Section("Lean Windows") {
            LabeledContent {
                HStack(spacing: 8) {
                    if applyingLean { ProgressView().controlSize(.small) }
                    Button("Apply Now") { applyLean() }
                        .disabled(!running || applyingLean)
                }
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Profile: \(Phase4Text.leanBadge(lean: leanStatus?.lean ?? false))")
                    if let outcome = leanStatus?.outcomeText {
                        Text(outcome).font(.callout).foregroundStyle(.secondary)
                    } else if let leanNotice {
                        Text(leanNotice).font(.callout).foregroundStyle(.secondary)
                    }
                }
            }
            if let details = leanStatus?.whatItDoes {
                DisclosureGroup("What Lean Windows changes", isExpanded: $showLeanDetails) {
                    Text(details).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                }
            }
        }
    }

    private var exclusionsSection: some View {
        Section("Defender scan exclusions") {
            if !exclusionsInfo.isEmpty {
                Text(exclusionsInfo).font(.callout).foregroundStyle(.secondary)
            }
            VStack(alignment: .leading, spacing: 6) {
                Text("Folders (one Windows path per line, e.g. D:\\Games)")
                    .font(.caption).foregroundStyle(.secondary)
                TextEditor(text: $exclusionsText)
                    .font(.body.monospaced())
                    .frame(height: 80)
                    .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(Color.primary.opacity(0.15)))
            }
            LabeledContent {
                Button("Save Exclusions") { saveExclusions() }
            } label: {
                if let exclusionsNotice {
                    Text(exclusionsNotice).font(.callout).foregroundStyle(.secondary)
                }
            }
        }
    }

    // MARK: Actions

    private func syncFromMachine() {
        enableRDP = machine.remoteDesktop ?? false
        enableSSH = machine.ssh ?? false
        if accountName.isEmpty, let install = library.install(of: machine), !install.account.isEmpty {
            accountName = install.account
        }
        guard isWindows else { return }
        let id = machine.agentID
        Task {
            let (lean, excl) = await Task.detached {
                (try? Core.machineLeanStatus(machine: id).get(), try? Core.machineScanExclusions(machine: id).get())
            }.value
            leanStatus = lean
            if let excl {
                exclusionsInfo = excl.whatItMeans
                exclusionsText = excl.folders.joined(separator: "\n")
            }
        }
    }

    private func runPing() {
        let id = machine.agentID
        Task {
            let res = await Task.detached { Core.guestPing(machine: id) }.value
            switch res {
            case .success(let guest): pingResult = "Guest agent online (\(guest))."
            case .failure(let err): pingResult = err.message
            }
        }
    }

    private func runIdle() {
        checkingIdle = true
        idleError = nil
        let id = machine.agentID
        Task {
            let res = await Task.detached { Core.guestIdle(machine: id) }.value
            checkingIdle = false
            switch res {
            case .success(let summary): idleSummary = summary
            case .failure(let err): idleError = err.message
            }
        }
    }

    private func saveRemoteAccess() {
        let id = machine.agentID
        let rdp: Bool? = isWindows ? enableRDP : nil
        let ssh = enableSSH
        Task {
            let res = await Task.detached { Core.guestSetRemoteAccess(machine: id, remoteDesktop: rdp, ssh: ssh) }.value
            switch res {
            case .success(let msg):
                remoteNotice = msg
                library.reload()
            case .failure(let err):
                remoteNotice = err.message
            }
        }
    }

    private func submitAccount() {
        let id = machine.agentID
        let action = accountAction
        let account = accountName
        let password = accountPassword
        accountPassword = ""
        Task {
            let res = await Task.detached {
                Core.guestAccount(machine: id, action: action, account: account, password: password)
            }.value
            switch res {
            case .success(let msg): accountNotice = msg
            case .failure(let err): accountNotice = err.message
            }
        }
    }

    private func applyLean() {
        applyingLean = true
        leanNotice = nil
        let id = machine.agentID
        Task {
            let res = await Task.detached { Core.machineApplyLean(machine: id) }.value
            applyingLean = false
            switch res {
            case .success(let status): leanStatus = status
            case .failure(let err): leanNotice = err.message
            }
        }
    }

    private func saveExclusions() {
        let id = machine.agentID
        let folders = Phase4Text.parseExclusionLines(exclusionsText)
        Task {
            let res = await Task.detached { Core.machineSetScanExclusions(machine: id, folders: folders) }.value
            switch res {
            case .success(let msg): exclusionsNotice = msg
            case .failure(let err): exclusionsNotice = err.message
            }
        }
    }
}
