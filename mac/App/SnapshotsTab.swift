// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// A machine's snapshots: the list, oldest first, with taking one, going back to one and deleting
/// one. Taking and going back wait for the machine to be off; the core refuses otherwise too.
struct SnapshotsTab: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @State private var list = SnapshotList()
    @State private var loaded = false
    @State private var problem: String?
    @State private var working = false
    @State private var naming = false
    @State private var newName = ""
    @State private var goingBack: MachineSnapshot?
    @State private var deleting: MachineSnapshot?

    private var running: Bool { library.status(of: machine).isAlive }

    /// An install that is under way or stopped on a failure, as the core counts it.
    private var installing: Bool {
        guard let state = library.install(of: machine)?.state else { return false }
        return state == "running" || state == "failed"
    }

    private var whyNot: String? {
        SnapshotText.whyNot(machine: machine.name, running: running, installing: installing)
    }

    private var full: String? {
        SnapshotText.full(machine: machine.name, count: list.snapshots.count, most: list.most)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Form {
                if machine.startable {
                    Section("Automatic Snapshots") {
                        Toggle(isOn: Binding(
                            get: { machine.autoSnapshot },
                            set: { library.setAutoSnapshot(machine, on: $0) }
                        )) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Save an automatic snapshot before changes")
                                Text(machine.throwaway
                                    ? "Throwaway machines reset every start, so automatic snapshots are skipped while throwaway mode is on."
                                    : "Keeps one automatic snapshot before driver updates, settings changes, or growing the disk. Manual snapshots are never touched.")
                                    .font(.callout)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        .disabled(working || whyNot != nil)
                    }
                }
                Section {
                    if loaded && list.snapshots.isEmpty {
                        Text(SnapshotText.none).foregroundStyle(.secondary)
                    }
                    ForEach(list.snapshots) { row($0) }
                } header: {
                    HStack {
                        Text("Snapshots")
                        Spacer()
                        if working { ProgressView().controlSize(.small) }
                        Button("Take Snapshot…") {
                            newName = ""
                            naming = true
                        }
                        .disabled(working || whyNot != nil || full != nil)
                    }
                } footer: {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(whyNot ?? full ?? SnapshotText.about)
                        Text(SnapshotText.space)
                    }
                    .font(.callout).foregroundStyle(.secondary)
                }
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            if let problem {
                Label(problem, systemImage: "exclamationmark.circle").foregroundStyle(.red)
            }
        }
        .task(id: machine.agentID) { await reload() }
        .onChange(of: running) { Task { await reload() } }
        .alert(SnapshotText.takeTitle, isPresented: $naming) {
            TextField("Name", text: $newName)
            Button("Take Snapshot", action: take)
                .disabled(!SnapshotText.canTake(name: newName, longest: list.longestName))
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(SnapshotText.takeMessage)
        }
        .confirmationDialog(goingBack.map(SnapshotText.goBackTitle) ?? "", isPresented: isShown($goingBack),
                            titleVisibility: .visible, presenting: goingBack) { snapshot in
            Button("Go Back", role: .destructive) { goBack(to: snapshot) }
            Button("Cancel", role: .cancel) {}
        } message: { snapshot in
            Text(SnapshotText.goBackMessage(machine: machine.name, snapshot: snapshot))
        }
        .confirmationDialog(deleting.map(SnapshotText.deleteTitle) ?? "", isPresented: isShown($deleting),
                            titleVisibility: .visible, presenting: deleting) { snapshot in
            Button("Delete", role: .destructive) { delete(snapshot) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text(SnapshotText.deleteMessage)
        }
    }

    private func row(_ snapshot: MachineSnapshot) -> some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: snapshot.name)
                Text(SnapshotText.detail(snapshot)).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
            Button("Go Back…") { goingBack = snapshot }
                .disabled(working || whyNot != nil)
            Button(role: .destructive) { deleting = snapshot } label: {
                Image(systemName: "trash")
            }
            .buttonStyle(.borderless)
            .help("Delete Snapshot")
            .accessibilityLabel("Delete Snapshot")
            .disabled(working)
        }
    }

    /// Shown while `value` holds something; dismissing clears it.
    private func isShown(_ value: Binding<MachineSnapshot?>) -> Binding<Bool> {
        Binding(get: { value.wrappedValue != nil }, set: { if !$0 { value.wrappedValue = nil } })
    }

    // MARK: Actions

    private func reload() async {
        let id = machine.agentID
        let result = await Task.detached { Core.snapshots(machine: id) }.value
        switch result {
        case .success(let found):
            list = found
        case .failure(let failure):
            problem = failure.text
        }
        loaded = true
    }

    private func take() {
        let (id, name) = (machine.agentID, newName)
        act { Core.takeSnapshot(machine: id, name: name) }
    }

    private func goBack(to snapshot: MachineSnapshot) {
        let id = machine.agentID
        act { Core.goBack(machine: id, to: snapshot.id) }
    }

    private func delete(_ snapshot: MachineSnapshot) {
        let id = machine.agentID
        act { Core.deleteSnapshot(machine: id, snapshot.id) }
    }

    /// Runs `change` off the main thread, then shows what it refused, if anything, and the list as
    /// it now is. Going back changes the disk, so the library reads the machine again too.
    private func act(_ change: @escaping @Sendable () -> String?) {
        working = true
        problem = nil
        Task {
            let refused = await Task.detached(operation: change).value
            working = false
            problem = refused
            await reload()
            library.reload()
        }
    }
}
