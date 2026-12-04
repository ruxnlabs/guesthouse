// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import Testing

struct Phase6TextTests {
    @Test
    func updateInstallInfoParsesCheckJson() {
        let json = #"{"state":"newer","version":"0.2.0","where":"https://x","can_install":true,"file":"Guesthouse-0.2.0.dmg","size":52428800}"#
        let info = UpdateInstallInfo(json: json)
        #expect(info.canInstall == true)
        #expect(info.version == "0.2.0")
        #expect(info.file == "Guesthouse-0.2.0.dmg")
        #expect(info.size == 52_428_800)

        let legacy = UpdateInstallInfo(json: #"{"state":"newer","version":"0.2.0","where":"https://x"}"#)
        #expect(legacy.canInstall == false)
        #expect(legacy.file == nil)
        #expect(legacy.size == nil)
    }

    @Test
    func copyAndPathHelpersFormatCleanly() {
        #expect(Phase6Text.formatBytes(104_857_600) == "100.0 MiB")
        #expect(Phase6Text.formatBytes(2_147_483_648) == "2.00 GiB")
        #expect(Phase6Text.installConfirmationMessage(version: "0.2.0", size: 52_428_800).contains("50.0 MiB"))
        #expect(Phase6Text.runningBlockedMessage(machineNames: ["Win11"]).contains("Win11"))
        let cmd = Phase6Text.shellQuotedDirectory(forExecutablePath: "/Applications/Guesthouse.app/Contents/Helpers/guesthouse-vm")
        #expect(cmd == #"export PATH='/Applications/Guesthouse.app/Contents/Helpers':"$PATH""#)
    }
}
