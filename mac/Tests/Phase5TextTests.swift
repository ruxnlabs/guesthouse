// SPDX-License-Identifier: GPL-2.0-or-later
import Testing

struct Phase5TextTests {
    @Test func usbFormattingAndRoleWarnings() {
        #expect(Phase5Text.usbBadge(vendorHex: "0781", productHex: "5581") == "0781:5581")
        #expect(Phase5Text.usbRoleWarning(roles: []) == nil)
        #expect(Phase5Text.usbRoleWarning(roles: ["keyboard", "mouse"]) == "Currently used by Mac as keyboard, mouse.")
    }

    @Test func securityAndMemoryShareHelpers() {
        #expect(Phase5Text.securitySummary(tpm: false, secureBoot: false) == "Off")
        #expect(Phase5Text.securitySummary(tpm: true, secureBoot: false) == "TPM 2.0")
        #expect(Phase5Text.securitySummary(tpm: false, secureBoot: true) == "Secure Boot")
        #expect(Phase5Text.securitySummary(tpm: true, secureBoot: true) == "TPM 2.0 + Secure Boot")
        #expect(Phase5Text.memoryFraction(usedBytes: 512, totalBytes: 1024) == 0.5)
        #expect(Phase5Text.memoryFraction(usedBytes: 2048, totalBytes: 1024) == 1.0)
        #expect(Phase5Text.memoryFraction(usedBytes: 100, totalBytes: 0) == 0.0)
        #expect(!Phase5Text.formatBytes(4_294_967_296).isEmpty)
    }
}
