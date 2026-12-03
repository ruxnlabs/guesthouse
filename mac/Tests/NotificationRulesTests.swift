// SPDX-License-Identifier: GPL-2.0-or-later
import XCTest

final class NotificationRulesTests: XCTestCase {
    func testDoesNotFireWhenDisabledOrAppActiveOrInitial() {
        let running = MachineStatus(state: "running", reason: nil)
        XCTAssertNil(NotificationRules.machineNotice(
            enabled: false, appActive: false, name: "Win", oldState: "starting", newStatus: running))
        XCTAssertNil(NotificationRules.machineNotice(
            enabled: true, appActive: true, name: "Win", oldState: "starting", newStatus: running))
        XCTAssertNil(NotificationRules.machineNotice(
            enabled: true, appActive: false, name: "Win", oldState: nil, newStatus: running))
    }

    func testMachineTransitions() {
        let running = MachineStatus(state: "running", reason: nil)
        XCTAssertEqual(
            NotificationRules.machineNotice(
                enabled: true, appActive: false, name: "Win", oldState: "starting", newStatus: running),
            .started(name: "Win"))

        let off = MachineStatus.off
        XCTAssertNil(NotificationRules.machineNotice(
            enabled: true, appActive: false, name: "Win", oldState: "stopping", newStatus: off))
        XCTAssertEqual(
            NotificationRules.machineNotice(
                enabled: true, appActive: false, name: "Win", oldState: "running", newStatus: off),
            .stopped(name: "Win"))

        let failed = MachineStatus(state: "failed", reason: "QEMU exited")
        XCTAssertEqual(
            NotificationRules.machineNotice(
                enabled: true, appActive: false, name: "Win", oldState: "running", newStatus: failed),
            .failed(name: "Win", reason: "QEMU exited"))
    }

    func testInstallTransitions() {
        let done = InstallStatus(
            machine: "win", guest: "windows", state: "done", step: nil, stepLabel: nil,
            percent: 100, secondsLeft: nil, stepIndex: nil, stepTotal: nil,
            needsInstaller: false, installerNote: nil, failureCode: nil,
            failureReason: nil, choices: [], account: "", needsPassword: false)
        XCTAssertEqual(
            NotificationRules.installNotice(
                enabled: true, appActive: false, name: "Win", oldState: "running", newInstall: done),
            .installDone(name: "Win"))
        XCTAssertNil(
            NotificationRules.installNotice(
                enabled: true, appActive: false, name: "Win", oldState: nil, newInstall: done))

        let failed = InstallStatus(
            machine: "win", guest: "windows", state: "failed", step: nil, stepLabel: nil,
            percent: 40, secondsLeft: nil, stepIndex: nil, stepTotal: nil,
            needsInstaller: false, installerNote: nil, failureCode: nil,
            failureReason: "No space", choices: [], account: "", needsPassword: false)
        XCTAssertEqual(
            NotificationRules.installNotice(
                enabled: true, appActive: false, name: "Win", oldState: "running", newInstall: failed),
            .installFailed(name: "Win", reason: "No space"))
    }
}
