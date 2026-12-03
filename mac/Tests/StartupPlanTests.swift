// SPDX-License-Identifier: GPL-2.0-or-later
import XCTest

final class StartupPlanTests: XCTestCase {
    func testDoesNothingUnlessLaunchedAtLogin() {
        let entries = [
            StartupPlan.Entry(id: "win", startable: true, startWithPC: true, state: "off"),
            StartupPlan.Entry(id: "ubu", startable: true, startWithPC: true, state: "off"),
        ]
        XCTAssertEqual(StartupPlan.machineIDsToAutoStart(launchedAtLogin: false, machines: entries), [])
    }

    func testStartsOnlyStartableEnabledOffMachinesAtLogin() {
        let entries = [
            StartupPlan.Entry(id: "win", startable: true, startWithPC: true, state: "off"),
            StartupPlan.Entry(id: "running", startable: true, startWithPC: true, state: "running"),
            StartupPlan.Entry(id: "manual", startable: true, startWithPC: false, state: "off"),
            StartupPlan.Entry(id: "unstartable", startable: false, startWithPC: true, state: "off"),
            StartupPlan.Entry(id: "ubu", startable: true, startWithPC: true, state: "off"),
        ]
        XCTAssertEqual(
            StartupPlan.machineIDsToAutoStart(launchedAtLogin: true, machines: entries),
            ["win", "ubu"]
        )
    }
}
