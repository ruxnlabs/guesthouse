// SPDX-License-Identifier: GPL-2.0-or-later
import Metal
import SwiftUI

/// Live host GPU + memory share panel displayed in OverviewTab.
struct ResourceMonitorCard: View {
    @State private var snapshot: TelemetrySnapshot?
    @State private var gpuName = ""
    @State private var gpuBudgetBytes: UInt64 = 0
    @State private var gpuAllocatedBytes: UInt64 = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                CardTitle("Host GPU & Memory Share")
                Spacer()
                Button("Refresh") { refresh() }
                    .buttonStyle(.borderless)
                    .font(.caption)
            }
            if !gpuName.isEmpty {
                HStack(spacing: 12) {
                    Text(gpuName).font(.subheadline.weight(.medium))
                    Text("Recommended max working set: \(Phase5Text.formatBytes(gpuBudgetBytes))")
                        .font(.caption).foregroundStyle(.secondary)
                    if gpuAllocatedBytes > 0 {
                        Text("App Metal: \(Phase5Text.formatBytes(gpuAllocatedBytes))")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
            if let snapshot {
                let used = snapshot.hostTotalMemoryBytes > snapshot.hostAvailableMemoryBytes
                    ? snapshot.hostTotalMemoryBytes - snapshot.hostAvailableMemoryBytes
                    : 0
                VStack(alignment: .leading, spacing: 4) {
                    ProgressView(value: Phase5Text.memoryFraction(usedBytes: used, totalBytes: snapshot.hostTotalMemoryBytes))
                    HStack {
                        Text("Host RAM: \(Phase5Text.formatBytes(used)) in use / \(Phase5Text.formatBytes(snapshot.hostTotalMemoryBytes)) total (\(snapshot.hostCpuCount) cores)")
                            .font(.caption).foregroundStyle(.secondary)
                        Spacer()
                        Text("Running VMs resident: \(Phase5Text.formatBytes(snapshot.totalGuestResidentBytes))")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
                let running = snapshot.machines.filter(\.running)
                if !running.isEmpty {
                    Divider()
                    ForEach(running) { vm in
                        HStack {
                            Text(vm.name).font(.caption.weight(.medium))
                            Spacer()
                            Text("VM \(vm.residentMemoryBytes.map(Phase5Text.formatBytes) ?? "—") / \(vm.allocatedMemoryMB / 1024) GiB")
                                .font(.caption).monospacedDigit().foregroundStyle(.secondary)
                            if let gfx = vm.graphicsMemoryBytes {
                                Text("Guard \(Phase5Text.formatBytes(gfx))")
                                    .font(.caption).monospacedDigit().foregroundStyle(.secondary)
                            }
                            if let frames = vm.framesPublished {
                                Text("\(frames) frames")
                                    .font(.caption).monospacedDigit().foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }
        }
        .card(padding: 16)
        .onAppear(perform: refresh)
        .task {
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                refresh()
            }
        }
    }

    private func refresh() {
        if let dev = MTLCreateSystemDefaultDevice() {
            gpuName = dev.name
            gpuBudgetBytes = dev.recommendedMaxWorkingSetSize
            gpuAllocatedBytes = UInt64(max(0, dev.currentAllocatedSize))
        }
        Task {
            snapshot = try? await Task.detached { try Core.telemetry().get() }.value
        }
    }
}
