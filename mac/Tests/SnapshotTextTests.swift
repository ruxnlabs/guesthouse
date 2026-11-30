// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import Testing

struct SnapshotTextTests {
    private let clean = MachineSnapshot(id: 3, name: "Clean", taken: 1_796_040_000, ownBytes: 1_500_000_000)

    @Test func theCoresListIsRead() throws {
        let json = #"{"snapshots": [{"id": 3, "name": "Clean", "taken": 1796040000, "own_bytes": null}], "most": 32, "longest_name": 60}"#
        let list = try JSONDecoder().decode(SnapshotList.self, from: Data(json.utf8))
        #expect(list.snapshots == [MachineSnapshot(id: 3, name: "Clean", taken: 1_796_040_000, ownBytes: nil)])
        #expect(list.most == 32 && list.longestName == 60)
    }

    @Test func aSnapshotSaysWhenItWasTakenAndWhatItHoldsOfItsOwn() {
        let detail = SnapshotText.detail(clean)
        #expect(detail.hasPrefix(SnapshotText.taken(clean.takenDate)))
        #expect(detail.hasSuffix("of its own"))
        let unknown = MachineSnapshot(id: 1, name: "x", taken: 0, ownBytes: nil)
        #expect(SnapshotText.detail(unknown) == SnapshotText.taken(unknown.takenDate))
    }

    @Test func anInstallComesBeforeRunningAsTheReasonAndAStoppedMachineHasNone() {
        #expect(SnapshotText.whyNot(machine: "W", running: false, installing: false) == nil)
        #expect(SnapshotText.whyNot(machine: "W", running: true, installing: false)?.hasPrefix("Shut W down") == true)
        #expect(SnapshotText.whyNot(machine: "W", running: true, installing: true) == "W has not finished installing.")
    }

    @Test func aFullMachineSaysSoInTheWindowsHostsWords() {
        #expect(SnapshotText.full(machine: "W", count: 31, most: 32) == nil)
        #expect(SnapshotText.full(machine: "W", count: 32, most: 32) == "W has 32 snapshots, the most a machine has. Delete one first.")
    }

    @Test func goingBackSaysWhatIsLostAndThatItCannotBeUndone() {
        #expect(SnapshotText.goBackTitle(clean) == "Go Back to Clean?")
        let message = SnapshotText.goBackMessage(machine: "Windows 11", snapshot: clean)
        #expect(message.hasPrefix("Everything done on Windows 11 since \(SnapshotText.taken(clean.takenDate)) is lost"))
        #expect(message.hasSuffix("This cannot be undone."))
        #expect(SnapshotText.deleteTitle(clean) == "Delete Clean?")
    }

    @Test func aNameNeedsSomethingButSpacesAndNoMoreThanTheLongest() {
        #expect(SnapshotText.canTake(name: " Clean ", longest: 60))
        #expect(!SnapshotText.canTake(name: " \n", longest: 60))
        #expect(SnapshotText.canTake(name: String(repeating: "é", count: 60), longest: 60))
        #expect(!SnapshotText.canTake(name: String(repeating: "x", count: 61), longest: 60))
    }
}
