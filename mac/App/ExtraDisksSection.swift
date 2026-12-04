// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// Extra virtual NVMe disks section inside a machine's Hardware tab.
struct ExtraDisksSection: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @State private var creating = false
    @State private var problem: String?
    @State private var detachingIndex: Int?

    private var running: Bool { library.status(of: machine).isAlive }
    private var atLimit: Bool { machine.extraDisks.count >= 4 }

    var body: some View {
        Section {
            if machine.extraDisks.isEmpty {
                Text("No extra disks attached.")
                    .foregroundStyle(.secondary)
            } else {
                ForEach(Array(machine.extraDisks.enumerated()), id: \.element.path) { index, disk in
                    row(disk, index: index)
                }
            }
            HStack {
                Button("Create Disk…") { creating = true }
                    .disabled(running || atLimit)
                Button("Attach Existing…", action: attachExisting)
                    .disabled(running || atLimit)
                Spacer()
            }
            if let problem {
                Label(problem, systemImage: "exclamationmark.circle")
                    .font(.callout)
                    .foregroundStyle(.red)
            }
        } header: {
            Text("Extra Virtual Disks")
        } footer: {
            Text(running
                ? "Shut the machine down to add or remove extra disks."
                : "Attached as extra NVMe drives (up to 4 raw .img disks).")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
        .sheet(isPresented: $creating) {
            CreateExtraDiskSheet(machine: machine) {
                problem = nil
                library.reload()
            }
        }
        .confirmationDialog(
            "Detach Extra Disk?",
            isPresented: Binding(get: { detachingIndex != nil }, set: { if !$0 { detachingIndex = nil } }),
            titleVisibility: .visible,
            presenting: detachingIndex
        ) { index in
            Button("Detach Only") { detach(at: index, deleteFile: false) }
            Button("Detach and Delete File", role: .destructive) { detach(at: index, deleteFile: true) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("External files outside the machine's folder are kept even when deleting.")
        }
    }

    private func row(_ disk: ExtraDisk, index: Int) -> some View {
        let usage = DiskUsage.read(path: disk.path)
        return HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(Phase3Text.extraDiskTitle(path: disk.path, label: disk.label, index: index))
                    if disk.readOnly {
                        Text("Read-only")
                            .font(.caption)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Color.secondary.opacity(0.15), in: Capsule())
                    }
                }
                Text(MachineFormat.disk(size: usage?.size, onDisk: usage?.onDisk))
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Button(role: .destructive) { detachingIndex = index } label: {
                Image(systemName: "trash")
            }
            .buttonStyle(.borderless)
            .help("Detach extra disk")
            .disabled(running)
        }
    }

    private func attachExisting() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.allowedContentTypes = [UTType(filenameExtension: "img")].compactMap { $0 }
        panel.message = "Choose a raw disk image (.img) to attach to \(machine.name)."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        let path = url.path(percentEncoded: false)
        let id = machine.agentID
        Task {
            let result = await Task.detached { Core.attachExtraDisk(machine: id, path: path, readOnly: false, label: nil) }.value
            switch result {
            case .success:
                problem = nil
                library.reload()
            case .failure(let error):
                problem = error.message
            }
        }
    }

    private func detach(at index: Int, deleteFile: Bool) {
        problem = library.detachExtraDisk(machine, at: index, deleteFile: deleteFile)
    }
}

/// Modal sheet to create a sparse raw extra disk image.
private struct CreateExtraDiskSheet: View {
    let machine: Machine
    let onCreated: () -> Void
    @Environment(\.dismiss) private var dismiss

    @State private var sizeGB = 32
    @State private var label = ""
    @State private var diskFolder = ""
    @State private var creating = false
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Create Extra Disk").font(.title2.weight(.semibold))
            Form {
                LabeledContent("Size") {
                    HStack {
                        Slider(value: Binding(get: { Double(sizeGB) }, set: { sizeGB = Int($0) }), in: 4...512, step: 4)
                        Text("\(sizeGB) GB").fontWeight(.semibold).frame(width: 64, alignment: .trailing)
                    }
                }
                TextField("Label (optional)", text: $label)
                LabeledContent("Location") {
                    HStack {
                        Text(Phase3Text.displayDiskFolder(diskFolder.isEmpty ? nil : diskFolder))
                            .foregroundStyle(diskFolder.isEmpty ? .secondary : .primary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Button("Choose…", action: chooseFolder)
                        if !diskFolder.isEmpty {
                            Button("Default") { diskFolder = "" }
                        }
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
                if creating { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                    .disabled(creating)
                Button("Create", action: create)
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(creating)
            }
        }
        .padding(24)
        .frame(width: 480)
    }

    private func chooseFolder() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.message = "Choose where to create the extra disk image."
        if panel.runModal() == .OK, let url = panel.url {
            diskFolder = url.path(percentEncoded: false)
        }
    }

    private func create() {
        creating = true
        problem = nil
        let id = machine.agentID
        let gb = UInt64(sizeGB)
        let folder = diskFolder.isEmpty ? nil : diskFolder
        let textLabel = label.trimmingCharacters(in: .whitespaces)
        Task {
            let result = await Task.detached {
                Core.createExtraDisk(machine: id, sizeGB: gb, folder: folder, label: textLabel.isEmpty ? nil : textLabel)
            }.value
            creating = false
            switch result {
            case .success:
                onCreated()
                dismiss()
            case .failure(let error):
                problem = error.message
            }
        }
    }
}
