// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
@preconcurrency import Metal

extension Library {
    var screenHost: ScreenHost {
        ScreenHost(
            statusOf: { [weak self] m in self?.status(of: m) ?? .off },
            shareOf: { [weak self] m in self?.agent.share(of: m) ?? .off },
            canStartMachine: { [weak self] m in
                guard let self else { return false }
                return Rules.canStart(
                    startable: m.startable,
                    problem: self.startPlan(for: m).problem != nil,
                    agentConnected: self.agent.connected,
                    state: self.status(of: m).state
                )
            },
            machineByID: { [weak self] id in self?.machines.first { $0.id == id } },
            reloadMachines: { [weak self] in self?.reload() },
            sessionFor: { [weak self] m in self?.screenSession(for: m) },
            setOpenSession: { [weak self] id, session in
                if let session {
                    self?.screens[id] = session
                } else {
                    self?.screens.removeValue(forKey: id)
                }
            },
            fetchFrameSync: { service, completion in
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        Library.shared.agent.fetchFrameSyncEvent(service: service, completion: completion)
                    }
                }
            },
            onStart: { [weak self] m in self?.start(m) },
            onShutDown: { [weak self] m in self?.shutDown(m, fromScreen: m.id) },
            onReport: { [weak self] m in self?.report(machine: m, kind: .picture) },
            requestProblemText: { [weak self] in self?.requestProblem },
            clearRequestProblem: { [weak self] in self?.requestProblem = nil }
        )
    }
}
