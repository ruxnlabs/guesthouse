// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Host USB device list and QMP hot-plug attach/detach section in HardwareTab.
struct UsbDevicesSection: View {
    let machine: Machine
    @Environment(Library.self) private var library

    @State private var devices: [UsbDeviceInfo] = []
    @State private var loading = false
    @State private var notice: String?

    private var running: Bool { library.status(of: machine).isAlive }

    var body: some View {
        Section("USB devices") {
            LabeledContent {
                HStack(spacing: 8) {
                    if loading { ProgressView().controlSize(.small) }
                    Button("Refresh") { loadDevices() }
                }
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Pass a USB device to this machine")
                    Text(running
                        ? "Requires QEMU built with libusb."
                        : "Start the machine to attach or detach USB devices.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            if devices.isEmpty && !loading {
                Text("No non-hub USB devices detected.")
                    .font(.callout).foregroundStyle(.secondary)
            } else {
                ForEach(devices) { dev in
                    LabeledContent {
                        Button(dev.attached ? "Detach" : "Attach") {
                            toggleDevice(dev)
                        }
                        .disabled(!running)
                    } label: {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("\(dev.name) (\(Phase5Text.usbBadge(vendorHex: dev.vendorHex, productHex: dev.productHex)))")
                            if let warn = Phase5Text.usbRoleWarning(roles: dev.roles) {
                                Text(warn).font(.caption).foregroundStyle(.orange)
                            }
                        }
                    }
                }
            }
            if let notice {
                Text(notice).font(.callout).foregroundStyle(.red)
            }
        }
        .onAppear(perform: loadDevices)
        .onChange(of: machine.id) { _, _ in loadDevices() }
    }

    private func loadDevices() {
        loading = true
        notice = nil
        let id = machine.agentID
        Task {
            let res = await Task.detached { Core.usbList(machine: id) }.value
            loading = false
            switch res {
            case .success(let list): devices = list
            case .failure(let err): notice = err.message
            }
        }
    }

    private func toggleDevice(_ dev: UsbDeviceInfo) {
        notice = nil
        let id = machine.agentID
        Task {
            let error = await Task.detached {
                if dev.attached {
                    return Core.usbDetach(machine: id, deviceID: dev.id)
                }
                return Core.usbAttach(machine: id, device: dev)
            }.value
            if let error {
                notice = error
            } else {
                loadDevices()
            }
        }
    }
}
