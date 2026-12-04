// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// What a machine's page shows about its graphics driver after the install, as the core says it
/// (`driver_update.rs`): the version in place, the buttons and why one is off, a request on its
/// way, a sentence, and the command a machine installed before driver updates needs once. The
/// clipboard's parts in a Windows machine come with it (`clipboard_parts.rs`).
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
    /// Nil for a machine that has no clipboard parts to speak of.
    var clipboard: ClipboardParts?

    static let none = DriverStatus(installed: nil, published: nil, offers: [], pending: nil, message: nil, command: nil)

    var isPending: Bool { pending != nil }
    var isClipboardPending: Bool { clipboard?.pending == true }

    func offer(_ action: String) -> Offer? { offers.first { $0.action == action } }
}

/// Key that triggers re-reading driver/clipboard status when a machine starts/stops or a request changes.
nonisolated struct DriverRefreshKey: Equatable {
    let running: Bool
    let requests: Int
}

/// The clipboard's serial port driver and helper in a Windows machine, as the core says them: each
/// part and whether the guest reported it in, Install Clipboard Support and why it is off, whether
/// a request waiting on the stick carries them, a sentence, and the one-time command when needed.
nonisolated struct ClipboardParts: Decodable, Equatable {
    struct Part: Decodable, Equatable, Identifiable {
        let part: String
        let title: String
        let installed: Bool
        var id: String { part }
    }

    let parts: [Part]
    let offer: DriverStatus.Offer?
    /// A request waiting on the stick carries them.
    let pending: Bool
    /// That request is for them alone, and can be taken back here.
    let takeBack: Bool
    let message: String?
    let command: String?

    enum CodingKeys: String, CodingKey {
        case parts, offer, pending, message, command
        case takeBack = "take_back"
    }
}
