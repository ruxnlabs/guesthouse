// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Pure formatting and validation helpers for Phase 5 features, shared between the app and tests.
nonisolated enum Phase5Text {
    static func usbBadge(vendorHex: String, productHex: String) -> String {
        "\(vendorHex):\(productHex)".uppercased()
    }

    static func usbRoleWarning(roles: [String]) -> String? {
        guard !roles.isEmpty else { return nil }
        return "Currently used by Mac as \(roles.joined(separator: ", "))."
    }

    static func securitySummary(tpm: Bool, secureBoot: Bool) -> String {
        switch (tpm, secureBoot) {
        case (true, true): "TPM 2.0 + Secure Boot"
        case (true, false): "TPM 2.0"
        case (false, true): "Secure Boot"
        case (false, false): "Off"
        }
    }

    static func memoryFraction(usedBytes: UInt64, totalBytes: UInt64) -> Double {
        guard totalBytes > 0 else { return 0 }
        return min(1.0, max(0.0, Double(usedBytes) / Double(totalBytes)))
    }

    static func formatBytes(_ bytes: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(min(bytes, UInt64(Int64.max))), countStyle: .memory)
    }
}
