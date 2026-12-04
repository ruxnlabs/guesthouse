// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

nonisolated struct UsbDeviceInfo: Decodable, Identifiable, Equatable {
    let id: String
    let vendorId: UInt16
    let productId: UInt16
    let vendorHex: String
    let productHex: String
    let name: String
    let manufacturer: String?
    let serial: String?
    let locationId: String
    let roles: [String]
    let attached: Bool

    enum CodingKeys: String, CodingKey {
        case id, name, manufacturer, serial, roles, attached
        case vendorId = "vendor_id"
        case productId = "product_id"
        case vendorHex = "vendor_hex"
        case productHex = "product_hex"
        case locationId = "location_id"
    }
}

nonisolated struct SecurityStatus: Decodable {
    let tpm: Bool
    let secureBoot: Bool
    let swtpmAvailable: Bool
    let swtpmPath: String?
    let secureBootFirmwareAvailable: Bool
    let windowsTestsigningWarning: String?

    enum CodingKeys: String, CodingKey {
        case tpm
        case secureBoot = "secure_boot"
        case swtpmAvailable = "swtpm_available"
        case swtpmPath = "swtpm_path"
        case secureBootFirmwareAvailable = "secure_boot_firmware_available"
        case windowsTestsigningWarning = "windows_testsigning_warning"
    }
}

nonisolated struct MachineTelemetry: Decodable, Identifiable {
    let id: String
    let name: String
    let kind: String
    let running: Bool
    let graphics: String
    let allocatedMemoryMB: UInt64
    let residentMemoryBytes: UInt64?
    let graphicsMemoryBytes: UInt64?
    let framesPublished: UInt64?
    let guardRefused: UInt64?
    let guardSpoiled: Bool?

    enum CodingKeys: String, CodingKey {
        case id, name, kind, running, graphics
        case allocatedMemoryMB = "allocated_memory_mb"
        case residentMemoryBytes = "resident_memory_bytes"
        case graphicsMemoryBytes = "graphics_memory_bytes"
        case framesPublished = "frames_published"
        case guardRefused = "guard_refused"
        case guardSpoiled = "guard_spoiled"
    }
}

nonisolated struct TelemetrySnapshot: Decodable {
    let hostTotalMemoryBytes: UInt64
    let hostAvailableMemoryBytes: UInt64
    let hostCpuCount: UInt32
    let totalGuestAllocatedMB: UInt64
    let totalGuestResidentBytes: UInt64
    let machines: [MachineTelemetry]

    enum CodingKeys: String, CodingKey {
        case machines
        case hostTotalMemoryBytes = "host_total_memory_bytes"
        case hostAvailableMemoryBytes = "host_available_memory_bytes"
        case hostCpuCount = "host_cpu_count"
        case totalGuestAllocatedMB = "total_guest_allocated_mb"
        case totalGuestResidentBytes = "total_guest_resident_bytes"
    }
}

nonisolated extension Core {
    private struct Phase5Error: Decodable {
        let error: String?
        let devices: [UsbDeviceInfo]?
    }

    private static func decodePhase5<T: Decodable>(_ type: T.Type, from ptr: UnsafeMutablePointer<CChar>?) -> Result<T, CoreError> {
        guard let ptr else {
            return .failure(CoreError(message: "The core gave no answer."))
        }
        defer { guesthouse_string_free(ptr) }
        let data = Data(String(cString: ptr).utf8)
        if let err = try? JSONDecoder().decode(Phase5Error.self, from: data), let message = err.error {
            return .failure(CoreError(message: message))
        }
        do {
            return .success(try JSONDecoder().decode(T.self, from: data))
        } catch {
            return .failure(CoreError(message: "The core's answer could not be read."))
        }
    }

    static func usbList(machine id: String) -> Result<[UsbDeviceInfo], CoreError> {
        decodePhase5(Phase5Error.self, from: guesthouse_usb_list(id)).map { $0.devices ?? [] }
    }

    static func usbAttach(machine id: String, device: UsbDeviceInfo) -> String? {
        if case .failure(let err) = decodePhase5(Phase5Error.self, from: guesthouse_usb_attach(id, device.vendorId, device.productId, device.id)) {
            return err.message
        }
        return nil
    }

    static func usbDetach(machine id: String, deviceID: String) -> String? {
        if case .failure(let err) = decodePhase5(Phase5Error.self, from: guesthouse_usb_detach(id, deviceID)) {
            return err.message
        }
        return nil
    }

    static func machineSecurityStatus(machine id: String) -> Result<SecurityStatus, CoreError> {
        decodePhase5(SecurityStatus.self, from: guesthouse_machine_security_status(id))
    }

    static func machineSetSecurity(machine id: String, tpm: Bool, secureBoot: Bool) -> String? {
        if case .failure(let err) = decodePhase5(Phase5Error.self, from: guesthouse_machine_set_security(id, tpm, secureBoot)) {
            return err.message
        }
        return nil
    }

    static func telemetry() -> Result<TelemetrySnapshot, CoreError> {
        decodePhase5(TelemetrySnapshot.self, from: guesthouse_telemetry())
    }
}
