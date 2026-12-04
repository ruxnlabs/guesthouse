// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Parsed download capabilities from `guesthouse_update_check` JSON when a newer version is out.
nonisolated struct UpdateInstallInfo: Equatable, Sendable {
    let canInstall: Bool
    let version: String?
    let file: String?
    let size: UInt64?

    init(json: String) {
        let obj = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [String: Any]
        canInstall = obj?["can_install"] as? Bool ?? false
        version = obj?["version"] as? String
        file = obj?["file"] as? String
        if let n = obj?["size"] as? NSNumber {
            size = n.uint64Value
        } else {
            size = nil
        }
    }
}

/// Pure formatting and user-copy helpers for Phase 6 self-update and CLI UI.
nonisolated enum Phase6Text {
    static func formatBytes(_ bytes: UInt64?) -> String {
        guard let bytes, bytes > 0 else { return "" }
        let mib = Double(bytes) / (1024.0 * 1024.0)
        if mib >= 1024.0 {
            return String(format: "%.2f GiB", mib / 1024.0)
        }
        return String(format: "%.1f MiB", mib)
    }

    static func installConfirmationMessage(version: String, size: UInt64?) -> String {
        let formatted = formatBytes(size)
        if formatted.isEmpty {
            return "Download Guesthouse \(version), verify its checksum and signature, replace this copy of Guesthouse.app, and relaunch."
        }
        return "Download Guesthouse \(version) (\(formatted)), verify its checksum and signature, replace this copy of Guesthouse.app, and relaunch."
    }

    static func runningBlockedMessage(machineNames: [String]) -> String {
        "Shut down running machines before installing an update: \(machineNames.joined(separator: ", "))."
    }

    static func shellQuotedDirectory(forExecutablePath path: String) -> String {
        let dir = URL(fileURLWithPath: path).deletingLastPathComponent().path
        let escaped = dir.replacingOccurrences(of: "'", with: "'\"'\"'")
        return "export PATH='\(escaped)':\"$PATH\""
    }
}
