// SPDX-License-Identifier: GPL-2.0-or-later
import Testing

struct Phase3TextTests {
    @Test func copyNameAndBadgeHelpers() {
        #expect(Phase3Text.defaultCopyName(from: "Windows 11") == "Windows 11 Copy")
        #expect(Phase3Text.defaultCopyName(from: "  ") == "Machine Copy")
        #expect(Phase3Text.machineBadge(throwaway: false, deleteWhenStopped: false) == nil)
        #expect(Phase3Text.machineBadge(throwaway: true, deleteWhenStopped: false) == "Throwaway")
        #expect(Phase3Text.machineBadge(throwaway: true, deleteWhenStopped: true) == "Temp copy")
    }

    @Test func diskDisplayHelpers() {
        #expect(Phase3Text.displayDiskFolder(nil) == "Default (Guesthouse folder)")
        #expect(Phase3Text.displayDiskFolder("") == "Default (Guesthouse folder)")
        #expect(Phase3Text.displayDiskFolder("/Volumes/SSD") == "/Volumes/SSD")
        #expect(Phase3Text.extraDiskTitle(path: "/a/games.img", label: "Games", index: 0) == "Games")
        #expect(Phase3Text.extraDiskTitle(path: "/a/games.img", label: nil, index: 0) == "games.img")
    }

    @Test func portForwardAndMACValidation() {
        let badPort = Phase3Text.parsePortForward(protocolName: "tcp", hostText: "80", guestText: "80")
        #expect(badPort.error != nil)
        let ok = Phase3Text.parsePortForward(protocolName: "udp", hostText: " 5000 ", guestText: "5001")
        #expect(ok.error == nil)
        #expect(ok.host == 5000)
        #expect(ok.guest == 5001)

        #expect(Phase3Text.macProblem("") == nil)
        #expect(Phase3Text.macProblem("52:54:00:ab:cd:ef") == nil)
        #expect(Phase3Text.macProblem("52-54-00-AB-CD-EF") == nil)
        #expect(Phase3Text.macProblem("53:54:00:ab:cd:ef") != nil)
        #expect(Phase3Text.macProblem("00:00:00:00:00:00") != nil)
        #expect(Phase3Text.macProblem("bad") != nil)
        #expect(Phase3Text.goBackTitle(snapshotName: "Automatic: before settings change") == "Go Back to \"Automatic: before settings change\"…")
    }
}
