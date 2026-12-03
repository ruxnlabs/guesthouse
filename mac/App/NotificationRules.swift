// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Pure rules for when background desktop notifications are posted.
nonisolated enum NotificationRules {
    enum Notice: Equatable {
        case started(name: String)
        case stopped(name: String)
        case failed(name: String, reason: String)
        case installDone(name: String)
        case installFailed(name: String, reason: String)
        case updateAvailable(version: String)

        var identifier: String {
            switch self {
            case .started(let name): "machine-started-\(name)"
            case .stopped(let name): "machine-stopped-\(name)"
            case .failed(let name, _): "machine-failed-\(name)"
            case .installDone(let name): "install-done-\(name)"
            case .installFailed(let name, _): "install-failed-\(name)"
            case .updateAvailable(let version): "update-\(version)"
            }
        }

        var title: String {
            switch self {
            case .started(let name): "\(name) started"
            case .stopped(let name): "\(name) stopped"
            case .failed(let name, _): "\(name) failed"
            case .installDone(let name): "\(name) is ready"
            case .installFailed(let name, _): "\(name) install failed"
            case .updateAvailable(let version): "Guesthouse \(version) is available"
            }
        }

        var body: String {
            switch self {
            case .started: "The machine is running."
            case .stopped: "The machine stopped unexpectedly."
            case .failed(_, let reason): reason.isEmpty ? "The machine stopped with an error." : reason
            case .installDone: "Installation finished."
            case .installFailed(_, let reason): reason.isEmpty ? "Installation stopped with an error." : reason
            case .updateAvailable: "Open Settings > Updates to view the release."
            }
        }
    }

    static func machineNotice(
        enabled: Bool,
        appActive: Bool,
        name: String,
        oldState: String?,
        newStatus: MachineStatus
    ) -> Notice? {
        guard enabled, !appActive, let oldState, oldState != newStatus.state else { return nil }
        switch (oldState, newStatus.state) {
        case ("starting", "running"):
            return .started(name: name)
        case ("starting", "failed"), ("running", "failed"):
            return .failed(name: name, reason: newStatus.reason ?? "")
        case ("running", "off"):
            // Stopping -> off is an expected shutdown; running -> off means it exited unexpectedly.
            return .stopped(name: name)
        default:
            return nil
        }
    }

    static func installNotice(
        enabled: Bool,
        appActive: Bool,
        name: String,
        oldState: String?,
        newInstall: InstallStatus
    ) -> Notice? {
        guard enabled, !appActive, oldState == "running", newInstall.state != oldState else { return nil }
        switch newInstall.state {
        case "done":
            return .installDone(name: name)
        case "failed":
            return .installFailed(name: name, reason: newInstall.failure?.reason ?? "")
        default:
            return nil
        }
    }
}
