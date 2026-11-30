// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// What a machine's page shows about its graphics driver after the install, as the core says it
/// (`driver_update.rs`): the version in place, the buttons and why one is off, a request on its
/// way, a sentence, and the command a machine installed before driver updates needs once.
nonisolated struct DriverStatus: Decodable, Equatable {
    struct Offer: Decodable, Equatable, Identifiable {
        let action: String
        let title: String
        let enabled: Bool
        let reason: String?
        var id: String { action }
    }

    struct Pending: Decodable, Equatable {
        let action: String
        let version: String
        /// `waiting` (for a start, or during one) or `restart` (in, and in use after a restart).
        let stage: String
    }

    /// The version the guest reported; nil when it has not.
    let installed: String?
    let published: String?
    let offers: [Offer]
    let pending: Pending?
    let message: String?
    let command: String?

    static let none = DriverStatus(installed: nil, published: nil, offers: [], pending: nil, message: nil, command: nil)

    func offer(_ action: String) -> Offer? { offers.first { $0.action == action } }
}
