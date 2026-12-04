// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import ServiceManagement
import GuesthouseCore
import SwiftUI

/// Opening the app when the person logs in, through the system's own login item.
enum LoginItem {
    static var isOn: Bool { SMAppService.mainApp.status == .enabled }

    /// Turns it on or off; returns why it did not work.
    static func set(_ on: Bool) -> String? {
        do {
            if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            return nil
        } catch {
            return String(localized: "Could not change it: \(error.localizedDescription)")
        }
    }
}

/// The app's version and the address of its releases.
enum AppInfo {
    static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0"
    }

    static var build: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "0"
    }

    static let website = URL(string: "https://guesthouse.ruxn.com")!
    /// The public project's source.
    static let source = URL(string: "https://github.com/ruxnlabs/guesthouse")!
}

/// Looking for a newer Guesthouse with the shared check, and keeping what it found.
enum UpdateCheck {
    /// A day, which is how often the app looks by itself.
    static let every: TimeInterval = 86_400

    /// Looks once, off the main thread, and keeps the answer and the time. Nothing is downloaded.
    static func run() async -> UpdateState {
        let version = AppInfo.version
        let nightly = UserDefaults.standard.bool(forKey: SettingsKey.nightlyChannel)
        let answer = await Task.detached { () -> String in
            guard let text = guesthouse_update_check(version, nightly) else { return "{}" }
            defer { guesthouse_string_free(text) }
            return String(cString: text)
        }.value
        UserDefaults.standard.set(answer, forKey: SettingsKey.updateFound)
        UserDefaults.standard.set(Date.now.timeIntervalSince1970, forKey: SettingsKey.updateCheckedAt)
        let parsed = UpdateState(json: answer)
        if case .newer(let version, _) = parsed,
           Notifications.enabled,
           !NSApp.isActive,
           UserDefaults.standard.string(forKey: SettingsKey.notifiedUpdateVersion) != version
        {
            UserDefaults.standard.set(version, forKey: SettingsKey.notifiedUpdateVersion)
            Notifications.post(.updateAvailable(version: version))
        }
        return parsed
    }

    /// At launch: looks if the person has not turned it off and it has been a day.
    static func runIfDue() {
        let defaults = UserDefaults.standard
        guard defaults.object(forKey: SettingsKey.autoCheckUpdates) as? Bool ?? true else { return }
        let last = defaults.double(forKey: SettingsKey.updateCheckedAt)
        guard Date.now.timeIntervalSince1970 - last >= every else { return }
        Task { _ = await run() }
    }

    static var kept: (state: UpdateState, at: Date?)? {
        guard let found = UserDefaults.standard.string(forKey: SettingsKey.updateFound) else { return nil }
        let at = UserDefaults.standard.double(forKey: SettingsKey.updateCheckedAt)
        return (UpdateState(json: found), at > 0 ? Date(timeIntervalSince1970: at) : nil)
    }

    static var keptInstallInfo: UpdateInstallInfo? {
        guard let found = UserDefaults.standard.string(forKey: SettingsKey.updateFound) else { return nil }
        return UpdateInstallInfo(json: found)
    }
}

/// Updates: which version this is, whether a newer one is out, verified self-update when the
/// release includes a signed `.dmg`, and the bundled `guesthouse-vm` CLI path.
struct UpdatesSettings: View {
    @Environment(Library.self) private var library
    @AppStorage(SettingsKey.autoCheckUpdates) private var auto = true
    @AppStorage(SettingsKey.nightlyChannel) private var nightly = false
    @State private var state = UpdateCheck.kept?.state
    @State private var installInfo = UpdateCheck.keptInstallInfo
    @State private var checkedAt = UpdateCheck.kept?.at
    @State private var checking = false
    @State private var installing = false
    @State private var confirmInstall = false
    @State private var installError: String?
    @State private var copiedCLI = false

    private var cliPath: String {
        Bundle.main.bundleURL
            .appending(path: "Contents/Helpers/guesthouse-vm")
            .path(percentEncoded: false)
    }

    private var cliExists: Bool {
        FileManager.default.isExecutableFile(atPath: cliPath)
    }

    var body: some View {
        Form {
            Section("Guesthouse") {
                LabeledContent {
                    HStack {
                        if checking || installing { ProgressView().controlSize(.small) }
                        if case .newer(let version, let page) = state {
                            if let info = installInfo, info.canInstall, info.version == version {
                                Button("Install Update…") {
                                    installError = nil
                                    confirmInstall = true
                                }
                                .disabled(checking || installing)
                            }
                            if let url = URL(string: page) {
                                Link("Open Its Page", destination: url)
                            }
                        }
                        Button("Check Now", action: check).disabled(checking || installing)
                    }
                } label: {
                    VStack(alignment: .leading, spacing: 2) {
                        Text((state ?? .cantTell).headline(current: AppInfo.version))
                        Text(state.map { $0.detail(lastChecked: checkedAt) }
                             ?? String(localized: "Not checked yet. Check Now looks once, and nothing is downloaded until you choose Install Update."))
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
                if let installError {
                    Text(installError).font(.callout).foregroundStyle(.red)
                }
                Toggle("Check for updates by itself", isOn: $auto)
                Toggle("Look for nightly builds", isOn: $nightly)
                Text("A nightly build is made from the newest source each night. It is for trying what is new, and it may be broken.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Section("Graphics drivers in your machines") {
                Text("A machine's driver is installed when it is made. Its version, and Install, Update and Reinstall Driver, are on the machine's Hardware page: a newer driver goes in at the machine's next start.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Section("Command-line tool") {
                LabeledContent("guesthouse-vm") {
                    if cliExists {
                        Button(copiedCLI ? "Copied" : "Copy PATH Command") {
                            let cmd = Phase6Text.shellQuotedDirectory(forExecutablePath: cliPath)
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(cmd, forType: .string)
                            copiedCLI = true
                        }
                    } else {
                        Text("Unavailable in this build").foregroundStyle(.secondary)
                    }
                }
                Text(cliPath)
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .confirmationDialog(
            "Install Guesthouse Update?",
            isPresented: $confirmInstall,
            titleVisibility: .visible
        ) {
            Button("Install and Relaunch") { performInstall() }
            Button("Cancel", role: .cancel) {}
        } message: {
            if case .newer(let version, _) = state {
                Text(Phase6Text.installConfirmationMessage(version: version, size: installInfo?.size))
            }
        }
    }

    private func check() {
        checking = true
        installError = nil
        Task {
            state = await UpdateCheck.run()
            installInfo = UpdateCheck.keptInstallInfo
            checkedAt = .now
            checking = false
        }
    }

    private func performInstall() {
        let runningNames = library.machines
            .filter { library.status(of: $0).isAlive }
            .map(\.name)
        if !runningNames.isEmpty {
            installError = Phase6Text.runningBlockedMessage(machineNames: runningNames)
            return
        }
        let bundlePath = Bundle.main.bundleURL.path(percentEncoded: false)
        let current = AppInfo.version
        let isNightly = nightly
        installing = true
        installError = nil
        Task {
            let result = await Task.detached {
                Core.installUpdate(currentVersion: current, nightly: isNightly, bundlePath: bundlePath)
            }.value
            installing = false
            switch result {
            case .failure(let err):
                installError = err.message
            case .success:
                await library.agent.retireBeforeUpdate()
                NSApp.terminate(nil)
            }
        }
    }
}

/// About: the name, the version, the licence and where to find the rest.
struct AboutSettings: View {
    var body: some View {
        VStack(spacing: 14) {
            Image(systemName: "house.fill")
                .font(.system(size: 44))
                .foregroundStyle(.white)
                .frame(width: 84, height: 84)
                .background(.tint, in: RoundedRectangle(cornerRadius: 20))
                .accessibilityHidden(true)
            VStack(spacing: 3) {
                Text("Guesthouse").font(.title2.weight(.semibold))
                Text("Version \(AppInfo.version) (\(AppInfo.build))").foregroundStyle(.secondary)
            }
            Text("Guesthouse is free software under the GPL, version 2 or later. The graphics driver it installs in Windows contains parts under the LGPL and parts under the MIT licence.")
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 440)
            HStack(spacing: 18) {
                Link("guesthouse.ruxn.com", destination: AppInfo.website)
                Link("Source Code", destination: AppInfo.source)
            }
            Text("ruxn").font(.caption).foregroundStyle(.secondary)
        }
        .padding(30)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
