// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Pure wording and input-parsing helpers shared between the app and unit tests.
nonisolated enum Phase3Text {
    static let defaultCopySuffix = " Copy"

    static func defaultCopyName(from name: String) -> String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "Machine Copy" : trimmed + defaultCopySuffix
    }

    static func machineBadge(throwaway: Bool, deleteWhenStopped: Bool) -> String? {
        if deleteWhenStopped { return "Temp copy" }
        if throwaway { return "Throwaway" }
        return nil
    }

    static func displayDiskFolder(_ folder: String?) -> String {
        guard let folder, !folder.isEmpty else { return "Default (Guesthouse folder)" }
        return folder
    }

    static func extraDiskTitle(path: String, label: String?, index: Int) -> String {
        if let label = label?.trimmingCharacters(in: .whitespaces), !label.isEmpty {
            return label
        }
        let name = URL(filePath: path).lastPathComponent
        return name.isEmpty ? "Extra Disk \(index + 1)" : name
    }

    static func parsePortForward(protocolName: String, hostText: String, guestText: String) -> (host: Int, guest: Int, error: String?) {
        let proto = protocolName.lowercased()
        guard proto == "tcp" || proto == "udp" else {
            return (0, 0, "Choose TCP or UDP.")
        }
        guard let host = Int(hostText.trimmingCharacters(in: .whitespaces)), (1024...65535).contains(host) else {
            return (0, 0, "Host port must be a number from 1024 to 65535.")
        }
        guard let guest = Int(guestText.trimmingCharacters(in: .whitespaces)), (1...65535).contains(guest) else {
            return (0, 0, "Guest port must be a number from 1 to 65535.")
        }
        return (host, guest, nil)
    }

    static func macProblem(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return nil }
        let normalized = trimmed.lowercased().replacing("-", with: ":")
        let parts = normalized.split(separator: ":", omittingEmptySubsequences: false)
        let validParts = parts.count == 6 && parts.allSatisfy { $0.count == 2 && $0.allSatisfy(\.isHexDigit) }
        guard validParts, let firstByte = UInt8(parts[0], radix: 16) else {
            return "A MAC address is six pairs of hex digits, like 52:54:00:ab:cd:ef."
        }
        if (firstByte & 1) == 1 {
            return "The first pair must be even (unicast address)."
        }
        if normalized == "00:00:00:00:00:00" {
            return "A network card cannot have an address of all zeros."
        }
        return nil
    }

    static func goBackTitle(snapshotName: String) -> String {
        "Go Back to \"\(snapshotName)\"…"
    }
}
