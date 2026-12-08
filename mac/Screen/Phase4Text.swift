// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Pure formatting and validation helpers for Phase 4 features, shared between the app and unit tests.
nonisolated enum Phase4Text {
    static func dropSummary(sent: [String], bytes: UInt64) -> String {
        let size = ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
        if sent.count == 1, let first = sent.first {
            return "Sent \(first) (\(size)) to the guest Desktop."
        }
        return "Sent \(sent.count) files (\(size)) to the guest Desktop."
    }

    static func idleBadge(state: String) -> String {
        switch state {
        case "idle": "Idle"
        case "busy": "Busy"
        default: "Cannot tell"
        }
    }

    static func leanBadge(lean: Bool) -> String {
        lean ? "Lean" : "Standard"
    }

    static func parseExclusionLines(_ text: String) -> [String] {
        text.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }

    static func remoteAccessSummary(isWindows: Bool, rdp: Bool?, ssh: Bool?) -> String {
        var parts: [String] = []
        if isWindows {
            parts.append("Remote Desktop: \(flagLabel(rdp))")
        }
        parts.append("SSH: \(flagLabel(ssh))")
        return parts.joined(separator: " · ")
    }

    private static func flagLabel(_ value: Bool?) -> String {
        switch value {
        case true: "On"
        case false: "Off"
        case nil: "Not configured"
        }
    }
}
