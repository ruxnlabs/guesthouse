// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI

/// The Guesthouse graphics driver in a machine: the version it reported, Install, Update or
/// Reinstall Driver when the core offers them, a request on its way, and the one command a Windows
/// machine installed before driver updates needs once. What is offered and every sentence are the
/// core's.
struct DriverSection: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @State private var status = DriverStatus.none
    @State private var looked = false
    @State private var downloading = false
    @State private var failure: String?

    private var running: Bool { library.status(of: machine).isAlive }

    /// Read again when the machine starts or stops, and after any request, the Clipboard
    /// section's among them.
    private struct RefreshKey: Equatable {
        let running: Bool
        let requests: Int
    }

    var body: some View {
        Group {
            LabeledContent("Guesthouse graphics driver") {
                Text(status.installed ?? String(localized: "Not reported")).foregroundStyle(.secondary)
            }
            if let message = status.message {
                Text(message).font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let command = status.command {
                commandRow(command)
            }
            if downloading {
                HStack {
                    ProgressView().controlSize(.small)
                    Text("Downloading and checking the driver…").font(.callout).foregroundStyle(.secondary)
                }
            }
            if let failure {
                Label(failure, systemImage: "exclamationmark.circle").foregroundStyle(.red)
            }
            buttons
        }
        .task(id: RefreshKey(running: running, requests: library.driverRequests)) { await refresh() }
    }

    private var buttons: some View {
        LabeledContent {
            HStack {
                if status.pending != nil {
                    Button("Take Back") { takeBack() }.disabled(running)
                }
                ForEach(status.offers) { offer in
                    Button(offer.title) { ask(offer.action) }
                        .disabled(!offer.enabled || downloading)
                        .help(offer.reason ?? "")
                }
            }
        } label: {
            if let reason = status.offers.compactMap(\.reason).first {
                Text(reason).font(.callout).foregroundStyle(.secondary)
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

    private func refresh() async {
        if looked {
            status = library.driverStatus(machine)
        } else {
            status = library.driverStatus(machine)
            status = await library.driverStatusAfterLooking(machine)
            looked = true
        }
    }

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
