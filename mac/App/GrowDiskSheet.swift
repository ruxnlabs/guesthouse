// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Lets the user grow a stopped machine's raw disk image in place.
struct GrowDiskSheet: View {
    let machine: Machine
    let currentBytes: Int64
    let onGrown: () -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var targetGB = 0
    @State private var problem: String?
    @State private var growing = false

    private let freeGB = Library.freeSpaceGB()
    private let maxGB = 4096

    private var currentGB: Int {
        max(1, Int((currentBytes + 1_073_741_823) / 1_073_741_824))
    }

    private var minGB: Int {
        min(maxGB, currentGB + 1)
    }

    private var sliderMax: Int {
        min(maxGB, max(256, ((currentGB + 256 + 7) / 8) * 8))
    }

    private var exceedsFreeSpace: Bool {
        guard let freeGB else { return false }
        return targetGB - currentGB > freeGB
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            VStack(alignment: .leading, spacing: 6) {
                Text("Grow Disk").font(.title2.weight(.semibold))
                Text("The guest will not see the new space until you extend its volume, which on Windows is in Disk Management (or with growpart and resize2fs on Linux). A disk cannot shrink again.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            VStack(spacing: 0) {
                row("Current size") {
                    Text("\(currentGB) GB").foregroundStyle(.secondary)
                    Spacer()
                }
                Divider()
                row("New size") {
                    Slider(
                        value: Binding(get: { Double(targetGB) }, set: { targetGB = Int($0) }),
                        in: Double(minGB)...Double(max(minGB, sliderMax)),
                        step: (sliderMax - minGB >= 8) ? 8 : 1
                    )
                    .accessibilityLabel("New disk size")
                    TextField("GB", value: $targetGB, format: .number)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 72)
                        .multilineTextAlignment(.trailing)
                    Stepper("GB", value: $targetGB, in: minGB...maxGB, step: 8)
                        .labelsHidden()
                    Text("GB").foregroundStyle(.secondary)
                }
            }
            .card(padding: 0)
            if exceedsFreeSpace, let freeGB {
                Label("This Mac has \(freeGB) GB free right now. Because the image is sparse, growing it fits now, but filling it past free space will run out of room.",
                      systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .font(.callout)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let problem {
                Label(problem, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                if growing { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Grow", action: grow)
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(growing || targetGB <= currentGB || targetGB > maxGB)
            }
        }
        .padding(28)
        .frame(width: 520)
        .onAppear {
            targetGB = min(maxGB, ((currentGB + 32 + 7) / 8) * 8)
            if targetGB <= currentGB { targetGB = minGB }
        }
    }

    private func row<Content: View>(_ title: LocalizedStringKey, @ViewBuilder _ content: () -> Content) -> some View {
        HStack(spacing: 12) {
            Text(title).foregroundStyle(.secondary).frame(width: 96, alignment: .leading)
            content()
        }
        .padding(.horizontal, 16)
        .frame(minHeight: 48)
    }

    private func grow() {
        growing = true
        problem = nil
        let wanted = targetGB
        let id = machine.agentID
        Task {
            let error = await Task.detached { Core.growDisk(machine: id, toGB: wanted) }.value
            growing = false
            if let error {
                problem = error
            } else {
                onGrown()
                dismiss()
            }
        }
    }
}
