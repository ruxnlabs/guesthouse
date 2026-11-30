// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import Testing

struct DriverStatusTests {
    /// The shape `driver_update::status` gives for a Windows machine installed before driver
    /// updates, waiting for the one-time command.
    @Test func theCoresAnswerIsReadWithItsCommandAndOffers() throws {
        let json = #"""
        {"installed": null, "published": "0.3.107",
         "offers": [{"action": "reinstall", "title": "Reinstall Driver", "enabled": false,
                     "reason": "A driver is waiting for the machine's next start."}],
         "pending": {"action": "reinstall", "version": "0.3.107", "stage": "waiting"},
         "message": "This machine was installed before driver updates were possible.",
         "command": "powershell -ExecutionPolicy Bypass -File \"$((Get-Volume -FileSystemLabel RUXN).DriveLetter):\\guesthouse-start.ps1\" -Register"}
        """#
        let status = try JSONDecoder().decode(DriverStatus.self, from: Data(json.utf8))
        #expect(status.installed == nil)
        #expect(status.pending?.stage == "waiting")
        #expect(status.offer("reinstall")?.enabled == false)
        #expect(status.offer("update") == nil)
        #expect(status.command?.hasSuffix(#"guesthouse-start.ps1" -Register"#) == true)
    }

    @Test func aMachineWithNothingToSayHasNoButtonsAndNoVersion() throws {
        let json = #"{"installed": null, "published": null, "offers": [], "pending": null, "message": null, "command": null}"#
        #expect(try JSONDecoder().decode(DriverStatus.self, from: Data(json.utf8)) == .none)
    }
}
