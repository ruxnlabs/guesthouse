// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI

/// The clipboard's serial port driver and helper in a Windows machine, under the Clipboard switch:
/// what the core says of them, Install Clipboard Support when it offers it (off with its reason, as
/// the driver's buttons are), a request for them alone to take back, and the one-time command a
/// machine installed before updates needs. They go in by the driver's own way (`driver_update`),
/// so this reads the driver's status and asks with the action `clipboard`.
struct ClipboardSupport: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @State private var parts: ClipboardParts?
    @State private var downloading = false
    @State private var failure: String?

    private var running: Bool { library.status(of: machine).isAlive }

    var body: some View {
        Group {
            if let parts {
                if let message = parts.message {
                    Text(message).font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let command = parts.command {
                    commandRow(command)
                }
                if downloading {
                    HStack {
                        ProgressView().controlSize(.small)
                        Text("Downloading and checking the serial port driver…").font(.callout).foregroundStyle(.secondary)
                    }
                }
                if let failure {
                    Label(failure, systemImage: "exclamationmark.circle").foregroundStyle(.red)
                }
                buttons(parts)
            }
        }
        .task(id: DriverRefreshKey(running: running, requests: library.driverRequests)) {
            parts = library.driverStatus(machine).clipboard
            if running, parts?.pending == true {
                await library.pollDriverStatus(for: machine, while: { $0.isClipboardPending }) { latest in
                    parts = latest.clipboard
                }
            }
        }
    }

    @ViewBuilder
    private func buttons(_ parts: ClipboardParts) -> some View {
        if parts.offer != nil || parts.takeBack {
            LabeledContent {
                HStack {
                    if parts.takeBack {
                        Button("Take Back") { takeBack() }.disabled(running)
                    }
                    if let offer = parts.offer {
                        Button(offer.title) { ask(offer.action) }
                            .disabled(!offer.enabled || downloading)
                            .help(offer.reason ?? "")
                    }
                }
            } label: {
                if let reason = parts.offer?.reason {
                    Text(reason).font(.callout).foregroundStyle(.secondary)
                }
            }
        }
    }

    private func commandRow(_ command: String) -> some View {
        HStack(alignment: .top) {
            Text(command)
                .font(.system(.callout, design: .monospaced))
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
            Button("Copy") {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(command, forType: .string)
            }
        }
    }

    // MARK: Actions

    private func ask(_ action: String) {
        downloading = true
        failure = nil
        Task {
            failure = await library.askForDriver(machine, action: action)
            downloading = false
            library.driverRequests += 1
        }
    }

    private func takeBack() {
        failure = Core.cancelDriver(machine: machine.agentID, running: running)
        library.driverRequests += 1
    }
}
