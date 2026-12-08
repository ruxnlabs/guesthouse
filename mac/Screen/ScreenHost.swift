// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import Foundation
@preconcurrency import Metal
import Observation

/// Bridges the screen viewer (`ScreenWindow`, `ScreenSession`) to either the host library window
/// or the standalone `guesthouse-screen` process without coupling the viewer to `Library`.
@MainActor @Observable
final class ScreenHost {
    var statusOf: (Machine) -> MachineStatus
    var shareOf: (Machine) -> ShareStatus
    var canStartMachine: (Machine) -> Bool
    var machineByID: (String) -> Machine?
    var reloadMachines: () -> Void
    var sessionFor: (Machine) -> ScreenSession?
    var setOpenSession: (String, ScreenSession?) -> Void
    var fetchFrameSync: @Sendable (String, @escaping @Sendable (MTLSharedEventHandle?) -> Void) -> Void
    var onStart: (Machine) -> Void
    var onShutDown: (Machine) -> Void
    var onReport: (Machine) -> Void
    var requestProblemText: () -> String?
    var clearRequestProblem: () -> Void

    init(
        statusOf: @escaping (Machine) -> MachineStatus,
        shareOf: @escaping (Machine) -> ShareStatus,
        canStartMachine: @escaping (Machine) -> Bool,
        machineByID: @escaping (String) -> Machine?,
        reloadMachines: @escaping () -> Void,
        sessionFor: @escaping (Machine) -> ScreenSession?,
        setOpenSession: @escaping (String, ScreenSession?) -> Void,
        fetchFrameSync: @escaping @Sendable (String, @escaping @Sendable (MTLSharedEventHandle?) -> Void) -> Void,
        onStart: @escaping (Machine) -> Void,
        onShutDown: @escaping (Machine) -> Void,
        onReport: @escaping (Machine) -> Void,
        requestProblemText: @escaping () -> String?,
        clearRequestProblem: @escaping () -> Void
    ) {
        self.statusOf = statusOf
        self.shareOf = shareOf
        self.canStartMachine = canStartMachine
        self.machineByID = machineByID
        self.reloadMachines = reloadMachines
        self.sessionFor = sessionFor
        self.setOpenSession = setOpenSession
        self.fetchFrameSync = fetchFrameSync
        self.onStart = onStart
        self.onShutDown = onShutDown
        self.onReport = onReport
        self.requestProblemText = requestProblemText
        self.clearRequestProblem = clearRequestProblem
    }
}
