// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

nonisolated extension Core {
    private struct Phase3Reply: Decodable {
        var id: String?
        var error: String?
        var problems: [String]?
        var snapshot: MachineSnapshot?
        var disk: ExtraDisk?
        var interfaces: [String]?
        var mac: String?
    }

    private static func decodeReply(_ ptr: UnsafeMutablePointer<CChar>?) -> Phase3Reply {
        guard let ptr else { return Phase3Reply(error: "The core gave no answer.") }
        defer { guesthouse_string_free(ptr) }
        return (try? JSONDecoder().decode(Phase3Reply.self, from: Data(String(cString: ptr).utf8)))
            ?? Phase3Reply(error: "The core's answer could not be read.")
    }

    static func duplicate(machine id: String, name: String, throwawayCopy: Bool) -> Result<String, CoreError> {
        let reply = decodeReply(guesthouse_machine_duplicate(id, name, throwawayCopy))
        if let newID = reply.id { return .success(newID) }
        return .failure(CoreError(message: reply.error ?? "Could not duplicate machine."))
    }

    static func setThrowaway(machine id: String, on: Bool) -> String? {
        decodeReply(guesthouse_machine_set_throwaway(id, on)).error
    }

    static func exportMachine(id: String, to destination: String) -> String? {
        decodeReply(guesthouse_machine_export(id, destination)).error
    }

    static func importMachine(archive: String, name: String?, firmwareDir: String?) -> Result<String, CoreError> {
        let reply = decodeReply(guesthouse_machine_import(archive, name, firmwareDir))
        if let newID = reply.id { return .success(newID) }
        return .failure(CoreError(message: reply.error ?? "Could not import machine."))
    }

    static func setAutoSnapshot(machine id: String, on: Bool) -> String? {
        decodeReply(guesthouse_machine_set_auto_snapshot(id, on)).error
    }

    static func latestAutoSnapshot(machine id: String) -> MachineSnapshot? {
        decodeReply(guesthouse_machine_latest_auto_snapshot(id)).snapshot
    }

    static func createExtraDisk(machine id: String, sizeGB: UInt64, folder: String?, label: String?) -> Result<ExtraDisk, CoreError> {
        let reply = decodeReply(guesthouse_machine_extra_disk_create(id, sizeGB, folder, label))
        if let disk = reply.disk { return .success(disk) }
        return .failure(CoreError(message: reply.error ?? "Could not create extra disk."))
    }

    static func attachExtraDisk(machine id: String, path: String, readOnly: Bool, label: String?) -> Result<ExtraDisk, CoreError> {
        let reply = decodeReply(guesthouse_machine_extra_disk_attach(id, path, readOnly, label))
        if let disk = reply.disk { return .success(disk) }
        return .failure(CoreError(message: reply.error ?? "Could not attach disk."))
    }

    static func detachExtraDisk(machine id: String, index: Int, deleteFile: Bool) -> String? {
        guard index >= 0 else { return "Invalid disk index." }
        return decodeReply(guesthouse_machine_extra_disk_detach(id, UInt32(index), deleteFile)).error
    }

    static func setNetwork(machine id: String, _ settings: NetworkSettings) -> [String] {
        guard let data = try? JSONEncoder().encode(settings),
              let json = String(data: data, encoding: .utf8)
        else { return ["Could not encode network settings."] }
        let reply = decodeReply(guesthouse_machine_set_network(id, json))
        if let problems = reply.problems { return problems }
        return reply.error.map { [$0] } ?? []
    }

    static func hostNetworkInterfaces() -> [String] {
        decodeReply(guesthouse_network_interfaces()).interfaces ?? []
    }

    static func generateNewMAC() -> String? {
        decodeReply(guesthouse_network_new_mac()).mac
    }
}
