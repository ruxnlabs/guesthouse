// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Viewing the machine's screen from other devices with remoteman: the switch, pairing, how to
/// connect, and the devices that can.
struct SharingTab: View {
    let machine: Machine
    @Environment(Library.self) private var library

    private var share: ShareStatus { library.agent.share(of: machine) }
    private var running: Bool { library.status(of: machine).state == "running" }

    /// The part of the row the pairing card takes beside the connect card.
    private static let pairingShare: CGFloat = 7.0 / 12

    var body: some View {
        VStack(spacing: 16) {
            AllowViewingCard(machine: machine)
            if machine.remoteView, running, share.state == .listening, let port = share.port {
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
