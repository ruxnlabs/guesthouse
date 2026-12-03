// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Pure wording and formatting helpers for the Shared Folder section in Hardware settings.
nonisolated enum SharedFolderText {
    static func displayFolder(_ folder: String?) -> String {
        guard let folder, !folder.isEmpty else { return "None" }
        return folder
    }

    static func guestLocation(kind: String) -> String {
        switch kind {
        case "windows":
            return "Appears as a network drive in Windows on the next start (files up to 4 GiB)."
        case "linux":
            return "Mounted at /mnt/Guesthouse via virtio-9p on the next start."
        default:
            return "Shared with the guest on the next start."
        }
    }

    static func manualMapCommand(address: String) -> String {
        "net use * \(address) /persistent:no"
    }
}
