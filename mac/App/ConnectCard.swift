// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI

/// What a person types into remoteman on the other device: the name, the address and the
/// fingerprint to compare.
struct ConnectCard: View {
    let machine: Machine
    let share: ShareStatus
    let port: Int
    @Environment(Library.self) private var library

    private var address: String { "\(LocalNetwork.address ?? LocalNetwork.hostName):\(port)" }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            CardTitle(verbatim: Wording.text("remote_view.connect_title"))
            Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 9) {
                row("Name", Text(machine.name))
                row(Wording.text("remote_view.address_label"), Text(address).font(.system(.callout, design: .monospaced)).textSelection(.enabled))
                if LocalNetwork.address != nil {
                    // Verbatim: as a string-catalog key the port would be written as a number, 7,792.
                    row("or", Text(verbatim: "\(LocalNetwork.hostName):\(port)").font(.system(.callout, design: .monospaced)).textSelection(.enabled))
                }
                if let short = share.shortFingerprint {
                    row(Wording.text("remote_view.fingerprint_label"), Text(short)
                        .font(.system(.callout, design: .monospaced))
                        .textSelection(.enabled)
                        .help(share.fingerprint ?? ""))
                }
            }
            Spacer(minLength: 0)
            HStack(spacing: 8) {
                Button(Wording.text("remote_view.copy_address")) {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(address, forType: .string)
                }
                .frame(maxWidth: .infinity)
                Button(Wording.text("remote_view.pair_new_device")) { library.pairNewDevice(machine) }
                    .frame(maxWidth: .infinity)
                    .disabled(share.pairing || share.pending != nil)
            }
        }
        .card(padding: 18, fillsHeight: true)
    }

    private func row(_ title: String, _ value: some View) -> some View {
        GridRow {
            Text(verbatim: title).foregroundStyle(.secondary)
            value.gridColumnAlignment(.trailing)
        }
    }
}
