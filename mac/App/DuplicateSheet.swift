// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Sheet for duplicating a stopped machine (or making a throwaway copy that deletes itself on stop).
struct DuplicateSheet: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @Environment(\.dismiss) private var dismiss

    @State private var name = ""
    @State private var throwawayCopy = false
    @State private var working = false
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Duplicate \(machine.name)").font(.title2.weight(.semibold))
                Text("Clones the machine's disk and firmware settings immediately on APFS without touching the original.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Form {
                TextField("Name", text: $name)
                Toggle(isOn: $throwawayCopy) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Throwaway copy (deletes when stopped)")
                        Text("Discards changes when shut down and removes the copy once its run ends.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .formStyle(.columns)
            if let problem {
                Label(problem, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                if working {
                    ProgressView().controlSize(.small)
                    Text("Duplicating…").foregroundStyle(.secondary)
                }
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                    .disabled(working)
                Button("Duplicate", action: duplicate)
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(working || name.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        }
        .padding(24)
        .frame(width: 480)
        .onAppear { name = Phase3Text.defaultCopyName(from: machine.name) }
    }

    private func duplicate() {
        working = true
        problem = nil
        let sourceID = machine.agentID
        let copyName = name.trimmingCharacters(in: .whitespaces)
        let isThrowaway = throwawayCopy
        Task {
            let result = await Task.detached { Core.duplicate(machine: sourceID, name: copyName, throwawayCopy: isThrowaway) }.value
            working = false
            switch result {
            case .success(let newID):
                library.reload()
                library.selection = library.machines.first(where: { $0.agentID == newID })?.id
                dismiss()
            case .failure(let error):
                problem = error.message
            }
        }
    }
}
