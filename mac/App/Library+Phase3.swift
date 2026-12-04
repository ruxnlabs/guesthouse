// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// Phase 3 machine actions on the library: throwaway mode, automatic snapshots, extra disks,
/// networking, duplication, and `.guesthouse` import/export.
extension Library {
    func setThrowaway(_ machine: Machine, on: Bool) {
        if let problem = Core.setThrowaway(machine: machine.agentID, on: on) {
            requestProblem = problem
            return
        }
        reload()
    }

    func setAutoSnapshot(_ machine: Machine, on: Bool) {
        if let problem = Core.setAutoSnapshot(machine: machine.agentID, on: on) {
            requestProblem = problem
            return
        }
        reload()
    }

    @discardableResult
    func detachExtraDisk(_ machine: Machine, at index: Int, deleteFile: Bool) -> String? {
        if let problem = Core.detachExtraDisk(machine: machine.agentID, index: index, deleteFile: deleteFile) {
            return problem
        }
        reload()
        return nil
    }

    func setNetwork(_ machine: Machine, to settings: NetworkSettings) -> [String] {
        let problems = Core.setNetwork(machine: machine.agentID, settings)
        reload()
        return problems
    }
}
