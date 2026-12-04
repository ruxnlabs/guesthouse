// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

nonisolated struct UpdateInstallOutcome: Decodable, Sendable {
    let version: String
    let appBundle: String
    let relaunching: Bool

    enum CodingKeys: String, CodingKey {
        case version, relaunching
        case appBundle = "app_bundle"
    }
}

nonisolated extension Core {
    private struct Phase6Error: Decodable {
        let error: String?
    }

    /// Downloads, verifies SHA-256 & Apple signature, stages the update, and launches the
    /// detached swapper that waits for this process to exit and relaunches the app.
    static func installUpdate(
        currentVersion: String,
        nightly: Bool,
        bundlePath: String,
        pid: UInt32 = UInt32(ProcessInfo.processInfo.processIdentifier)
    ) -> Result<UpdateInstallOutcome, CoreError> {
        guard let raw = guesthouse_update_install(currentVersion, nightly, bundlePath, pid) else {
            return .failure(CoreError(message: "No answer from update installer."))
        }
        defer { guesthouse_string_free(raw) }
        let json = String(cString: raw)
        let data = Data(json.utf8)
        if let err = try? JSONDecoder().decode(Phase6Error.self, from: data), let msg = err.error {
            return .failure(CoreError(message: msg))
        }
        do {
            return .success(try JSONDecoder().decode(UpdateInstallOutcome.self, from: data))
        } catch {
            return .failure(CoreError(message: "Invalid self-update response: \(error.localizedDescription)"))
        }
    }
}
