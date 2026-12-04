// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// The overview: the machine's screen as a picture with its name and buttons on it, and four
/// small facts under it.
struct OverviewTab: View {
    let machine: Machine
    @Environment(Library.self) private var library
    /// Read so the notice looks again when a QEMU is chosen in Settings.
    @AppStorage(SettingsKey.qemuPath) private var qemuSetting = ""
    @State private var autoSnapshot: MachineSnapshot?
    @State private var confirmingGoBack = false
    @State private var goBackError: String?

    private var machineStatus: MachineStatus { library.status(of: machine) }

    var body: some View {
        VStack(spacing: 16) {
            if machine.startable, let sentence = library.startPlan(for: machine).problem {
                MissingQEMUNotice(sentence: sentence)
            }
            if machineStatus.state == "failed", let snap = autoSnapshot {
                GoBackNotice(machineName: machine.name, snapshot: snap) {
                    confirmingGoBack = true
                }
            }
            if let goBackError {
                Label(goBackError, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red)
                    .card()
            }
            OverviewHero(machine: machine)
            FactCards(machine: machine)
            ResourceMonitorCard()
        }
        .task(id: "\(machine.agentID)-\(machineStatus.state)") {
            guard machine.startable, machineStatus.state == "failed" else {
                autoSnapshot = nil
                return
            }
            let id = machine.agentID
            autoSnapshot = await Task.detached { Core.latestAutoSnapshot(machine: id) }.value
        }
        .confirmationDialog(
            autoSnapshot.map(SnapshotText.goBackTitle) ?? "",
            isPresented: $confirmingGoBack,
            titleVisibility: .visible,
            presenting: autoSnapshot
        ) { snap in
            Button("Go Back", role: .destructive) {
                let id = machine.agentID
                Task {
                    let error = await Task.detached { Core.goBack(machine: id, to: snap.id) }.value
                    goBackError = error
                    library.reload()
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { snap in
            Text(SnapshotText.goBackMessage(machine: machine.name, snapshot: snap))
        }
    }
}

/// Offers one-click recovery back to the automatic snapshot after a failed start.
private struct GoBackNotice: View {
    let machineName: String
    let snapshot: MachineSnapshot
    let onGoBack: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "clock.arrow.circlepath")
                .foregroundStyle(.orange)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("\(machineName) failed to start.")
                Text("An automatic snapshot (\(snapshot.name)) is available.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Button(Phase3Text.goBackTitle(snapshotName: snapshot.name), action: onGoBack)
        }
        .card()
    }
}

/// Why Start is off when there is no QEMU, and the way to fix it.
struct MissingQEMUNotice: View {
    let sentence: String

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
                .accessibilityHidden(true)
            Text(sentence)
            Spacer()
            SettingsLink { Text("Open Settings") }
        }
        .card()
    }
}
