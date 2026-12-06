// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Per-VM opt-in consent toggle for local `ruxn-mcp` clients.
struct McpCard: View {
    let machine: Machine
    @Environment(Library.self) private var library

    var body: some View {
        HStack(spacing: 16) {
            VStack(alignment: .leading, spacing: 3) {
                Text("Allow MCP control")
                    .font(.headline)
                Text("Off by default. Lets a local AI client using ruxn-mcp inspect and control this machine while it runs.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer()
            Toggle("Allow MCP control", isOn: allowed)
                .labelsHidden()
                .toggleStyle(.switch)
        }
        .card(padding: 16)
    }

    private var allowed: Binding<Bool> {
        Binding(get: { machine.allowMcp }, set: { library.setAllowMcp(machine, allowed: $0) })
    }
}
