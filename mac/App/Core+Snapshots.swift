// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

/// Snapshots are clones on the Mac's own disk, quick to make, but each call reads or renames files:
/// call these off the main thread. Those that change something give nil when it worked, else the
/// sentence to show.
nonisolated extension Core {
    static func snapshots(machine id: String) -> Result<SnapshotList, SnapshotProblem> {
        guard let text = guesthouse_snapshot_list(id) else { return .failure(SnapshotProblem(text: noAnswer)) }
        defer { guesthouse_string_free(text) }
        let data = Data(String(cString: text).utf8)
        if let list = try? JSONDecoder().decode(SnapshotList.self, from: data) { return .success(list) }
        return .failure(SnapshotProblem(text: error(in: data) ?? "The core's answer could not be read."))
    }

    static func takeSnapshot(machine id: String, name: String) -> String? {
        reply(guesthouse_snapshot_take(id, name))
    }

    static func goBack(machine id: String, to snapshot: UInt64) -> String? {
        reply(guesthouse_snapshot_go_back(id, snapshot))
    }

    static func deleteSnapshot(machine id: String, _ snapshot: UInt64) -> String? {
        reply(guesthouse_snapshot_delete(id, snapshot))
    }

    private static let noAnswer = "The core gave no answer."

    private static func reply(_ text: UnsafeMutablePointer<CChar>?) -> String? {
        guard let text else { return noAnswer }
        defer { guesthouse_string_free(text) }
        return error(in: Data(String(cString: text).utf8))
    }

    private static func error(in data: Data) -> String? {
        (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
    }
}

/// Why the snapshots could not be listed.
nonisolated struct SnapshotProblem: Error {
    let text: String
}
