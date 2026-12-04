// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Asking for a newer graphics driver in an installed machine. The core decides what is offered and
/// does the work (`driver_update.rs`); this runs it off the main thread.
extension Library {
    static let driverPollInterval: Duration = .seconds(2)

    /// Downloads and checks the newest driver and attaches it on a stick to the machine's next start.
    /// Nil when it worked, else the reason, in a sentence.
    func askForDriver(_ machine: Machine, action: String) async -> String? {
        let id = machine.agentID
        let running = status(of: machine).isAlive
        return await Task.detached { Core.askForDriver(machine: id, action: action, running: running) }.value
    }

    /// The driver's state, after a look at the file site for the newest version, which is what
    /// Update is offered against.
    func driverStatusAfterLooking(_ machine: Machine) async -> DriverStatus {
        let id = machine.agentID
        await Task.detached { Core.lookForDriver(machine: id) }.value
        return Core.driverStatus(machine: id, running: status(of: machine).isAlive)
    }

    func driverStatus(_ machine: Machine) -> DriverStatus {
        Core.driverStatus(machine: machine.agentID, running: status(of: machine).isAlive)
    }

    func driverStatusInBackground(_ machine: Machine) async -> DriverStatus {
        let id = machine.agentID
        let running = status(of: machine).isAlive
        return await Task.detached { Core.driverStatus(machine: id, running: running) }.value
    }

    /// Polls `driverStatusInBackground` while the machine stays running and `shouldContinue` holds,
    /// delivering each snapshot to `onUpdate` without mutating `driverRequests`.
    func pollDriverStatus(
        for machine: Machine,
        interval: Duration = Library.driverPollInterval,
        while shouldContinue: (DriverStatus) -> Bool,
        onUpdate: (DriverStatus) -> Void
    ) async {
        while !Task.isCancelled && status(of: machine).isAlive {
            try? await Task.sleep(for: interval)
            guard !Task.isCancelled && status(of: machine).isAlive else { break }
            let latest = await driverStatusInBackground(machine)
            onUpdate(latest)
            if !shouldContinue(latest) { break }
        }
    }
}
