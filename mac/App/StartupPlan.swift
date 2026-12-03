// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Pure selection of machines that should start automatically when Guesthouse opens at login.
nonisolated enum StartupPlan {
    struct Entry: Equatable {
        let id: String
        let startable: Bool
        let startWithPC: Bool
        let state: String
    }

    /// Returns the IDs of machines to start after a login launch: only startable machines that have
    /// `startWithPC` turned on and are currently `"off"`.
    static func machineIDsToAutoStart(launchedAtLogin: Bool, machines: [Entry]) -> [String] {
        guard launchedAtLogin else { return [] }
        return machines
            .filter { $0.startable && $0.startWithPC && $0.state == "off" }
            .map(\.id)
    }
}
