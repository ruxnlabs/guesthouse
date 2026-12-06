// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Viewing the machine's screen from other devices with remoteman: the switch, pairing, how to
/// connect, and the devices that can.
struct SharingTab: View {
    let machine: Machine
    @Environment(Library.self) private var library

    private var share: ShareStatus { library.agent.share(of: machine) }

    /// The part of the row the pairing card takes beside the connect card.
    private static let pairingShare: CGFloat = 7.0 / 12

    var body: some View {
        VStack(spacing: 16) {
            McpCard(machine: machine)
            AllowViewingCard(machine: machine)
            // Shown for as long as the share is live, whatever the machine's state is called: a
            // machine that was asked to stop and has not stopped is still up and still shared.
            if machine.remoteView, share.state == .listening, let port = share.port {
                SplitRow(leadingShare: Self.pairingShare) {
                    PairingCard(machine: machine, share: share)
                    ConnectCard(machine: machine, share: share, port: port)
                }
                DevicesCard(machine: machine, share: share)
                Text("Only devices you accepted here can connect. Anyone on the same network can ask to pair while pairing is open.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }
}
