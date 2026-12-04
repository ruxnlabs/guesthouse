// SPDX-License-Identifier: GPL-2.0-or-later
import Testing

struct Phase4TextTests {
    @Test func dropSummaryFormatsSingleAndMultipleFiles() {
        let one = Phase4Text.dropSummary(sent: ["notes.txt"], bytes: 2048)
        #expect(one.contains("notes.txt"))
        #expect(one.contains("guest Desktop"))

        let many = Phase4Text.dropSummary(sent: ["a.txt", "b.txt"], bytes: 1024 * 1024)
        #expect(many.contains("2 files"))
    }

    @Test func idleLeanAndExclusionHelpers() {
        #expect(Phase4Text.idleBadge(state: "idle") == "Idle")
        #expect(Phase4Text.idleBadge(state: "busy") == "Busy")
        #expect(Phase4Text.idleBadge(state: "cannot_tell") == "Cannot tell")
        #expect(Phase4Text.leanBadge(lean: true) == "Lean")
        #expect(Phase4Text.leanBadge(lean: false) == "Standard")

        let parsed = Phase4Text.parseExclusionLines("\n  D:\\Games  \r\n\n C:\\Build \n ")
        #expect(parsed == ["D:\\Games", "C:\\Build"])

        #expect(Phase4Text.remoteAccessSummary(isWindows: true, rdp: true, ssh: false) == "Remote Desktop: On · SSH: Off")
        #expect(Phase4Text.remoteAccessSummary(isWindows: false, rdp: nil, ssh: nil) == "SSH: Not configured")
    }
}
