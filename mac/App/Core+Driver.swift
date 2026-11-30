// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

/// A machine's graphics driver after its install, through the core (`driver_update_ffi.rs`).
nonisolated extension Core {
    /// The driver's state for machine `id`. With the machine off, a request whose result is in is
    /// ended here, so this is also what reads the result of the last start.
    static func driverStatus(machine id: String, running: Bool) -> DriverStatus {
        guard let text = guesthouse_driver_update_status(id, running) else { return .none }
        defer { guesthouse_string_free(text) }
        return (try? JSONDecoder().decode(DriverStatus.self, from: Data(String(cString: text).utf8))) ?? .none
    }

    /// Asks for `action` (install, update, reinstall): the newest package is downloaded, checked
    /// and put on the stick for the next start. Nil when it worked, else the reason. Downloads:
    /// call it off the main thread.
    static func askForDriver(machine id: String, action: String, running: Bool) -> String? {
        reasonIfFailed(guesthouse_driver_update_ask(id, action, running))
    }

    /// Takes a waiting request back. Nil when it worked, else the reason.
    static func cancelDriver(machine id: String, running: Bool) -> String? {
        reasonIfFailed(guesthouse_driver_update_cancel(id, running))
    }

    /// Looks at the file site for the newest driver for the machine's guest, which the next status
    /// then offers as Update. Waits for the network: call it off the main thread.
    static func lookForDriver(machine id: String) {
        if let text = guesthouse_driver_update_look(id) { guesthouse_string_free(text) }
    }

    private static func reasonIfFailed(_ text: UnsafeMutablePointer<CChar>?) -> String? {
        guard let text else { return "The core gave no answer." }
        defer { guesthouse_string_free(text) }
        let object = try? JSONSerialization.jsonObject(with: Data(String(cString: text).utf8)) as? [String: Any]
        if object?["ok"] as? Bool == true { return nil }
        return object?["error"] as? String ?? "The core's answer could not be read."
    }
}
