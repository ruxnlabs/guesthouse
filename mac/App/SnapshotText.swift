// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// A snapshot as the core lists it.
nonisolated struct MachineSnapshot: Identifiable, Equatable, Decodable {
    let id: UInt64
    let name: String
    /// Seconds since 1970.
    let taken: UInt64
    /// What its clones hold that nothing else shares, which deleting it frees; nil where the
    /// volume does not say.
    let ownBytes: Int64?

    enum CodingKeys: String, CodingKey {
        case id, name, taken
        case ownBytes = "own_bytes"
    }

    var takenDate: Date { Date(timeIntervalSince1970: TimeInterval(taken)) }
}

/// A machine's snapshots as the core lists them, with its limits.
nonisolated struct SnapshotList: Equatable, Decodable {
    var snapshots: [MachineSnapshot] = []
    /// The most a machine has.
    var most = 32
    var longestName = 60

    enum CodingKeys: String, CodingKey {
        case snapshots, most
        case longestName = "longest_name"
    }
}

/// The sentences of the Snapshots tab, in the Linux host's words where it has them.
nonisolated enum SnapshotText {
    static let about = String(localized: "A snapshot keeps the disk and the firmware settings as they are, so you can go back to them later.")

    /// How a snapshot takes room, which its own size alone would not make plain.
    static let space = String(localized: "A snapshot shares space with the disk until either changes, so it takes almost nothing at first and grows as the guest writes. The size beside each one is what deleting it frees.")

    static let none = String(localized: "None yet")
    static let takeTitle = String(localized: "Take a Snapshot")
    static let takeMessage = String(localized: "This keeps the disk and the firmware settings as they are now.")
    static let deleteMessage = String(localized: "You can no longer go back to it. The machine stays as it is now.")

    /// When it was taken, as the Linux host writes it: "30 November 2026, 14:05".
    static func taken(_ date: Date) -> String {
        date.formatted(.dateTime.day().month(.wide).year().hour().minute())
    }

    /// The line under a snapshot's name: when it was taken and what it holds of its own.
    static func detail(_ snapshot: MachineSnapshot) -> String {
        let when = taken(snapshot.takenDate)
        guard let own = snapshot.ownBytes else { return when }
        return String(localized: "\(when), \(MachineFormat.fileSize(own)) of its own")
    }

    /// Why snapshots can't be taken or gone back to now, or nil when they can. A snapshot can be
    /// deleted at any time, as it is a file of its own.
    static func whyNot(machine: String, running: Bool, installing: Bool) -> String? {
        if installing { return String(localized: "\(machine) has not finished installing.") }
        if running { return String(localized: "Shut \(machine) down to take a snapshot or go back to one.") }
        return nil
    }

    /// Whether another can be taken, or why not: a machine has `most` at most.
    static func full(machine: String, count: Int, most: Int) -> String? {
        count >= most ? String(localized: "\(machine) has \(most) snapshots, the most a machine has. Delete one first.") : nil
    }

    static func goBackTitle(_ snapshot: MachineSnapshot) -> String {
        String(localized: "Go Back to \(snapshot.name)?")
    }

    static func goBackMessage(machine: String, snapshot: MachineSnapshot) -> String {
        String(localized: "Everything done on \(machine) since \(taken(snapshot.takenDate)) is lost: files, programs and changes to the guest. If the disk grew since then, it shrinks back. Other snapshots stay. This cannot be undone.")
    }

    static func deleteTitle(_ snapshot: MachineSnapshot) -> String {
        String(localized: "Delete \(snapshot.name)?")
    }

    /// A name the Take button can go ahead with: something other than spaces, and not too long.
    static func canTake(name: String, longest: Int) -> Bool {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return !trimmed.isEmpty && trimmed.count <= longest
    }
}
