// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

nonisolated struct DropFilesResult: Decodable {
    let sent: [String]
    let bytes: UInt64
}

nonisolated struct IdleSummary: Decodable {
    let state: String
    let headline: String
    let lines: [String]
    let limits: String
}

nonisolated struct LeanStatus: Decodable {
    let lean: Bool
    let outcomeText: String?
    let whatItDoes: String

    enum CodingKeys: String, CodingKey {
        case lean
        case outcomeText = "outcome_text"
        case whatItDoes = "what_it_does"
    }
}

nonisolated struct ScanExclusionsState: Decodable {
    let folders: [String]
    let whatItMeans: String
    let maxFolders: Int

    enum CodingKeys: String, CodingKey {
        case folders
        case whatItMeans = "what_it_means"
        case maxFolders = "max_folders"
    }
}

nonisolated extension Core {
    private struct Phase4ErrorReply: Decodable {
        let error: String?
        let message: String?
        let guest: String?
    }

    private static func decodeJSON<T: Decodable>(_ type: T.Type, from ptr: UnsafeMutablePointer<CChar>?) -> Result<T, CoreError> {
        guard let ptr else {
            return .failure(CoreError(message: "The core gave no answer."))
        }
        defer { guesthouse_string_free(ptr) }
        let data = Data(String(cString: ptr).utf8)
        if let err = try? JSONDecoder().decode(Phase4ErrorReply.self, from: data), let message = err.error {
            return .failure(CoreError(message: message))
        }
        do {
            return .success(try JSONDecoder().decode(T.self, from: data))
        } catch {
            return .failure(CoreError(message: "The core's answer could not be read."))
        }
    }

    static func guestPing(machine id: String) -> Result<String, CoreError> {
        decodeJSON(Phase4ErrorReply.self, from: guesthouse_guest_ping(id)).map { $0.guest ?? "guest" }
    }

    static func guestDropFiles(machine id: String, paths: [String]) -> Result<DropFilesResult, CoreError> {
        guard let encoded = try? JSONEncoder().encode(paths),
              let json = String(data: encoded, encoding: .utf8)
        else {
            return .failure(CoreError(message: "Could not encode dropped paths."))
        }
        return decodeJSON(DropFilesResult.self, from: guesthouse_guest_drop_files(id, json))
    }

    static func guestIdle(machine id: String) -> Result<IdleSummary, CoreError> {
        decodeJSON(IdleSummary.self, from: guesthouse_guest_idle(id))
    }

    static func guestSetRemoteAccess(machine id: String, remoteDesktop: Bool?, ssh: Bool?) -> Result<String, CoreError> {
        let rdpFlag: Int32 = remoteDesktop.map { $0 ? 1 : 0 } ?? -1
        let sshFlag: Int32 = ssh.map { $0 ? 1 : 0 } ?? -1
        return decodeJSON(Phase4ErrorReply.self, from: guesthouse_guest_set_remote_access(id, rdpFlag, sshFlag))
            .map { $0.message ?? "Updated remote access settings." }
    }

    static func guestAccount(machine id: String, action: String, account: String, password: String) -> Result<String, CoreError> {
        decodeJSON(Phase4ErrorReply.self, from: guesthouse_guest_account(id, action, account, password))
            .map { $0.message ?? "Updated guest account." }
    }

    static func machineLeanStatus(machine id: String) -> Result<LeanStatus, CoreError> {
        decodeJSON(LeanStatus.self, from: guesthouse_machine_lean_status(id))
    }

    static func machineApplyLean(machine id: String) -> Result<LeanStatus, CoreError> {
        decodeJSON(LeanStatus.self, from: guesthouse_machine_apply_lean(id))
    }

    static func machineScanExclusions(machine id: String) -> Result<ScanExclusionsState, CoreError> {
        decodeJSON(ScanExclusionsState.self, from: guesthouse_machine_scan_exclusions(id))
    }

    static func machineSetScanExclusions(machine id: String, folders: [String]) -> Result<String, CoreError> {
        guard let encoded = try? JSONEncoder().encode(folders),
              let json = String(data: encoded, encoding: .utf8)
        else {
            return .failure(CoreError(message: "Could not encode scan exclusions."))
        }
        return decodeJSON(Phase4ErrorReply.self, from: guesthouse_machine_set_scan_exclusions(id, json))
            .map { $0.message ?? "Updated scan exclusions." }
    }
}
