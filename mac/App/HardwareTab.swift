// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// This Mac's size, for saying how much of it a machine has.
enum ThisMac {
    static var processors: Int { ProcessInfo.processInfo.activeProcessorCount }
    static var memoryMB: Int { Int(ProcessInfo.processInfo.physicalMemory / 1_048_576) }

    /// Memory that is free now or that the Mac can give back at once (inactive, purgeable and
    /// speculative pages), in megabytes; nil if the system will not say.
    static var availableMB: Int? {
        var stats = vm_statistics64()
        var count = mach_msg_type_number_t(MemoryLayout<vm_statistics64>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &stats) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                host_statistics64(mach_host_self(), HOST_VM_INFO64, $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { return nil }
        let pages = UInt64(stats.free_count) + UInt64(stats.inactive_count) + UInt64(stats.purgeable_count)
            + UInt64(stats.speculative_count)
        return Int(pages * UInt64(getpagesize()) / 1_048_576)
    }
}

/// What the machine has, in four groups: its size, its screen, its graphics and how it starts.
/// Processors and memory change while it is turned off and take effect at its next start; the
/// screen's two choices are the app's and take effect at once.
struct HardwareTab: View {
    let machine: Machine
    @Environment(Library.self) private var library
    @State private var cores = 0
    @State private var memoryGB = 0
    @State private var problems: [String] = []
    @State private var usage: DiskUsage?
    @State private var growingDisk = false
    @AppStorage private var follows: Bool
    @AppStorage private var sharp: Bool
    @AppStorage private var opensFullscreen: Bool
    @AppStorage private var hideBar: Bool
    @AppStorage private var fixedResolution: String
    @AppStorage private var fixedRefreshHz: Int
    @State private var usingCustomHz = false
    @State private var customHzText = ""

    init(machine: Machine) {
        self.machine = machine
        _follows = AppStorage(wrappedValue: true, ScreenPrefs.followsKey(machine.id))
        _sharp = AppStorage(wrappedValue: true, ScreenPrefs.sharpKey(machine.id))
        _opensFullscreen = AppStorage(wrappedValue: false, ScreenPrefs.opensFullscreenKey(machine.id))
        _hideBar = AppStorage(wrappedValue: false, ScreenPrefs.hideBarKey(machine.id))
        _fixedResolution = AppStorage(wrappedValue: WantedScreen.defaultResolution, ScreenPrefs.fixedResolutionKey(machine.id))
        _fixedRefreshHz = AppStorage(wrappedValue: WantedScreen.defaultRefreshHz, ScreenPrefs.fixedRefreshHzKey(machine.id))
    }

    private var running: Bool { library.status(of: machine).isAlive }
    private var hostGB: Int { ThisMac.memoryMB / 1024 }

    /// The processor counts to choose from, always including the machine's own.
    private var choices: [Int] {
        var all = [2, 4, 6, 8, 12, 16].filter { $0 <= ThisMac.processors }
        if !all.contains(machine.cores) { all.append(machine.cores) }
        return all.sorted()
    }

    private var memoryRange: ClosedRange<Int> {
        2...max(2, hostGB - 2, machine.memoryMB / 1024)
    }

    private var changed: Bool {
        cores != machine.cores || memoryGB * 1024 != machine.memoryMB
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Form {
                sizeSection
                ExtraDisksSection(machine: machine)
                if machine.startable { NetworkSection(machine: machine) }
                screenSection
                if machine.clipboard != nil { clipboardSection }
                if machine.startable && (machine.kind == "windows" || machine.kind == "linux") {
                    SharedFolderSection(machine: machine)
                }
                if machine.startable { soundSection }
                if machine.startable {
                    UsbDevicesSection(machine: machine)
                    SecuritySection(machine: machine)
                }
                graphicsSection
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            ForEach(problems, id: \.self) { problem in
                Label(problem, systemImage: "exclamationmark.circle").foregroundStyle(.red)
            }
            HStack {
                Text(running
                    ? "Shut the machine down to change its processors, memory or disk."
                    : "Processors and memory change at its next start.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                Spacer()
                Button("Revert") { load() }
                    .disabled(!changed)
                Button("Save") { save() }
                    .buttonStyle(.borderedProminent)
                    .disabled(!changed || running)
            }
        }
        .onAppear(perform: load)
        .onChange(of: machine) { load() }
        .task(id: machine.disk) { usage = DiskUsage.read(path: machine.disk) }
        .sheet(isPresented: $growingDisk) {
            if let usage {
                GrowDiskSheet(machine: machine, currentBytes: usage.size) {
                    self.usage = DiskUsage.read(path: machine.disk)
                    library.reload()
                }
            }
        }
    }

    // MARK: Groups

    private var currentDiskGB: Int {
        guard let size = usage?.size else { return 0 }
        return Int((size + 1_073_741_823) / 1_073_741_824)
    }

    private var sizeSection: some View {
        Section("Size") {
            LabeledContent("Processors") {
                HStack {
                    Picker("Processors", selection: $cores) {
                        ForEach(choices, id: \.self) { Text("\($0)").tag($0) }
                    }
                    .pickerStyle(.segmented).labelsHidden().fixedSize()
                    Text("of this Mac's \(ThisMac.processors)").foregroundStyle(.secondary)
                }
            }
            .disabled(running)
            LabeledContent("Memory") {
                HStack {
                    Slider(value: Binding(get: { Double(memoryGB) }, set: { memoryGB = Int($0) }),
                           in: Double(memoryRange.lowerBound)...Double(memoryRange.upperBound), step: 1)
                        .accessibilityLabel("Memory")
                    Text("\(memoryGB) GB").fontWeight(.semibold)
                    Text("of \(hostGB) GB").foregroundStyle(.secondary)
                }
            }
            .disabled(running)
            LabeledContent("Disk") {
                HStack {
                    Text(MachineFormat.disk(size: usage?.size, onDisk: usage?.onDisk)).foregroundStyle(.secondary)
                    Button("Grow…") { growingDisk = true }
                        .disabled(running || usage == nil || currentDiskGB >= 4096)
                }
            }
        }
    }

    /// Linux and Windows machines on guarded graphics take their window's size; other machines do not yet.
    private var followsNote: String {
        if machine.kind == "linux" && machine.graphics == "guarded" {
            return String(localized: "The machine's screen is always the size of its window. Sharp or Standard counts from the next start.")
        }
        if machine.kind == "windows" && machine.graphics == "guarded" {
            return String(localized: "The machine's screen is always the size of its window.")
        }
        return String(localized: "The machine's screen is always the size of its window. Not working yet: the guest cannot be told the size, so it keeps its own.")
    }

    private var screenSection: some View {
        Section("Screen") {
            Toggle(isOn: $follows) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Size follows the window")
                    Text(followsNote).font(.callout).foregroundStyle(.secondary)
                }
            }
            LabeledContent {
                Picker("On a Retina display", selection: $sharp) {
                    Text("Sharp").tag(true)
                    Text("Standard").tag(false)
                }
                .pickerStyle(.segmented).labelsHidden().fixedSize()
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("On a Retina display")
                    Text("Sharp draws every pixel. Standard is lighter on the GPU.").font(.callout).foregroundStyle(.secondary)
                }
            }
            if !follows {
                Picker("Resolution", selection: $fixedResolution) {
                    ForEach(WantedScreen.presetResolutions, id: \.self) { Text($0).tag($0) }
                }
                LabeledContent("Refresh rate") {
                    HStack {
                        Picker("Refresh rate", selection: Binding(
                            get: { usingCustomHz || !WantedScreen.presetRefreshRates.contains(fixedRefreshHz) ? -1 : fixedRefreshHz },
                            set: { picked in
                                if picked == -1 {
                                    usingCustomHz = true
                                    customHzText = "\(fixedRefreshHz)"
                                } else {
                                    usingCustomHz = false
                                    fixedRefreshHz = picked
                                }
                            }
                        )) {
                            ForEach(WantedScreen.presetRefreshRates, id: \.self) { Text("\($0) Hz").tag($0) }
                            Text("Custom").tag(-1)
                        }
                        .labelsHidden().fixedSize()
                        if usingCustomHz || !WantedScreen.presetRefreshRates.contains(fixedRefreshHz) {
                            TextField("Hz", text: $customHzText)
                                .frame(width: 64)
                                .onSubmit { applyCustomHz() }
                            Button("Apply", action: applyCustomHz)
                        }
                    }
                }
            }
            Toggle(isOn: $opensFullscreen) {
                Text("Open in fullscreen")
            }
            Toggle(isOn: $hideBar) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Hide the toolbar")
                    Text("Move the pointer to the top edge of the screen window to show controls.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
        }
        .onChange(of: fixedResolution) { _, _ in applyFixedIfNeeded() }
        .onChange(of: fixedRefreshHz) { _, _ in applyFixedIfNeeded() }
        .onChange(of: sharp) { _, _ in applyFixedIfNeeded() }
        .onChange(of: follows) { _, _ in applyFixedIfNeeded() }
    }

    /// Only a Linux or Windows machine the app starts has the clipboard's port. A Windows machine
    /// needs the port's driver and the helper too, which `ClipboardSupport` offers to put in.
    private var clipboardSection: some View {
        Section("Clipboard") {
            Toggle(isOn: Binding(
                get: { machine.clipboardShared },
                set: { library.setClipboard(machine, shared: $0) }
            )) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Share copied text with this Mac")
                    Text("While the machine's window is open, text you copy on the Mac can be pasted in the machine, and text copied there on the Mac. Off unless you turn it on. A machine installed before this needs its driver package updated first; a Windows machine can also take just the clipboard's parts, below.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            if machine.kind == "windows" { ClipboardSupport(machine: machine) }
        }
    }

    /// Only a startable machine has the sound card.
    private var soundSection: some View {
        Section("Sound") {
            Toggle(isOn: Binding(
                get: { machine.sound },
                set: { library.setSound(machine, on: $0) }
            )) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Play the machine's sound on this Mac")
                    Text(running
                        ? "Takes effect the next time the machine starts. There is no microphone."
                        : "The machine always has a sound card; off, it plays into nothing. There is no microphone.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
        }
    }

    private var graphicsSection: some View {
        Section("Graphics") {
            Picker("Drawn by", selection: Binding(
                get: { machine.graphics },
                set: { choice in
                    if let problem = Core.setGraphics(machine: machine.agentID, to: choice) { problems = [problem] }
                    library.reload()
                }
            )) {
                Text("This Mac's GPU, protected").tag("guarded")
                Text("QEMU's own device").tag("qemu")
            }
            .disabled(running)
            if machine.kind == "linux" && machine.startable { guestGraphicsPicker }
            DriverSection(machine: machine)
            if machine.graphics == "qemu" {
                Text("QEMU's own device runs inside QEMU, without the guard that protects this Mac. Use it to compare, not for everyday work.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    /// Which way a Linux machine's programs reach the GPU. The guest is told at each start
    /// (`guest_graphics` in machine.json). With Kosmodrom the machine also gets a graphics device
    /// of Kosmodrom's alone once its guest's driver knows it; PVG keeps Apple's device.
    private var guestGraphicsPicker: some View {
        LabeledContent {
            Picker("Graphics", selection: Binding(
                get: { machine.shownGuestGraphics },
                set: { library.setGuestGraphics(machine, to: $0) }
            )) {
                Text("Kosmodrom").tag("kosm")
                Text("PVG").tag("pvg")
            }
            .pickerStyle(.segmented).labelsHidden().fixedSize()
        } label: {
            VStack(alignment: .leading, spacing: 2) {
                Text("Graphics in the machine")
                Text("Takes effect the next time the machine starts. With Kosmodrom, a machine whose driver is 0.1.16 or newer has a graphics device of Kosmodrom's alone. PVG keeps Apple's graphics device.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    // MARK: Actions

    private func load() {
        cores = machine.cores
        memoryGB = machine.memoryMB / 1024
        problems = []
        usingCustomHz = !WantedScreen.presetRefreshRates.contains(fixedRefreshHz)
        customHzText = "\(fixedRefreshHz)"
    }

    private func applyCustomHz() {
        guard let parsed = Int(customHzText.trimmingCharacters(in: .whitespaces)) else { return }
        let clamped = WantedScreen.clampedFixedRefreshHz(parsed)
        fixedRefreshHz = clamped
        customHzText = "\(clamped)"
        usingCustomHz = !WantedScreen.presetRefreshRates.contains(clamped)
    }

    private func applyFixedIfNeeded() {
        guard running, !follows, machine.graphics == "guarded",
              let wanted = WantedScreen.fixed(resolution: fixedResolution, refreshHz: fixedRefreshHz, sharp: sharp)
        else { return }
        let id = machine.agentID
        Task.detached { _ = Core.setWantedScreen(machine: id, wanted) }
    }

    private func save() {
        problems = Core.setHardware(machine: machine.agentID, cores: cores, memoryMB: memoryGB * 1024)
        library.reload()
    }
}
