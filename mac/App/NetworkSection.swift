// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Per-machine networking section in the Hardware tab: NAT (with port forwards), bridged (`vmnet`),
/// or offline (`none`), plus optional custom MAC address.
struct NetworkSection: View {
    let machine: Machine
    @Environment(Library.self) private var library

    @State private var mode = "nat"
    @State private var macText = ""
    @State private var bridgeInterface = ""
    @State private var forwards: [PortForward] = []
    @State private var interfaces: [String] = []
    @State private var newProto = "tcp"
    @State private var newHostPort = ""
    @State private var newGuestPort = ""
    @State private var problems: [String] = []
    @State private var addError: String?

    private var running: Bool { library.status(of: machine).isAlive }

    private var currentSettings: NetworkSettings {
        NetworkSettings(
            mode: mode,
            mac: macText.trimmingCharacters(in: .whitespaces).isEmpty ? nil : macText.trimmingCharacters(in: .whitespaces),
            forwards: mode == "nat" ? forwards : [],
            bridgeInterface: mode == "bridged"
                ? (bridgeInterface.isEmpty ? nil : bridgeInterface)
                : machine.network.bridgeInterface
        )
    }

    private var changed: Bool {
        currentSettings != machine.network
    }

    var body: some View {
        Section {
            Picker("Network mode", selection: $mode) {
                Text("NAT (Default)").tag("nat")
                Text("Bridged (vmnet)").tag("bridged")
                Text("No Network").tag("none")
            }
            .disabled(running)

            if mode != "none" {
                LabeledContent("MAC address") {
                    HStack(spacing: 8) {
                        TextField("", text: $macText, prompt: Text("Automatic"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .font(.body.monospaced())
                            .lineLimit(1)
                            .frame(minWidth: 180)
                            .disabled(running)
                        Button("Generate") {
                            if let generated = Core.generateNewMAC() { macText = generated }
                        }
                        .disabled(running)
                        if !macText.isEmpty {
                            Button("Clear") { macText = "" }
                                .disabled(running)
                        }
                    }
                }
                if let hint = Phase3Text.macProblem(macText) {
                    Label(hint, systemImage: "exclamationmark.circle")
                        .font(.callout)
                        .foregroundStyle(.orange)
                }
            }

            if mode == "bridged" {
                LabeledContent("Host interface") {
                    Picker("Host interface", selection: $bridgeInterface) {
                        if interfaces.isEmpty {
                            Text("No active interfaces found").tag("")
                        }
                        ForEach(interfaces, id: \.self) { iface in
                            Text(iface).tag(iface)
                        }
                    }
                    .labelsHidden()
                    .fixedSize()
                    .disabled(running || interfaces.isEmpty)
                }
                Text("Bridged networking connects to your Mac's physical network via vmnet and requires a QEMU built with vmnet and vmnet privileges.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }

            if mode == "nat" {
                forwardsEditor
                Text("Traffic uses QEMU user-mode NAT (host loopback blocked). Custom upstream DNS and VPN-only outbound interface binding are Linux-host-only.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }

            ForEach(problems, id: \.self) { problem in
                Label(problem, systemImage: "exclamationmark.circle")
                    .font(.callout)
                    .foregroundStyle(.red)
            }

            if changed {
                HStack {
                    Spacer()
                    Button("Revert Network") { load() }
                        .disabled(running)
                    Button("Save Network", action: save)
                        .buttonStyle(.borderedProminent)
                        .disabled(running)
                }
            }
        } header: {
            Text("Network")
        }
        .onAppear(perform: load)
        .onChange(of: machine) { load() }
    }

    @ViewBuilder
    private var forwardsEditor: some View {
        if !forwards.isEmpty {
            ForEach(Array(forwards.enumerated()), id: \.element.id) { index, rule in
                HStack {
                    Text("\(rule.protocolName.uppercased())  127.0.0.1:\(rule.host) → guest:\(rule.guest)")
                        .font(.callout.monospaced())
                    Spacer()
                    Button(role: .destructive) { forwards.remove(at: index) } label: {
                        Image(systemName: "trash")
                    }
                    .buttonStyle(.borderless)
                    .disabled(running)
                }
            }
        }
        LabeledContent("Add port forward") {
            HStack(spacing: 6) {
                Picker("Protocol", selection: $newProto) {
                    Text("TCP").tag("tcp")
                    Text("UDP").tag("udp")
                }
                .labelsHidden()
                .fixedSize()
                TextField("", text: $newHostPort, prompt: Text("Host ≥1024"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .lineLimit(1)
                    .frame(width: 96)
                Text("→").foregroundStyle(.secondary)
                TextField("", text: $newGuestPort, prompt: Text("Guest"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .lineLimit(1)
                    .frame(width: 68)
                Button("Add", action: addForward)
                    .disabled(running || newHostPort.isEmpty || newGuestPort.isEmpty)
            }
            .disabled(running)
        }
        if let addError {
            Label(addError, systemImage: "exclamationmark.circle")
                .font(.callout)
                .foregroundStyle(.red)
        }
    }

    private func load() {
        mode = machine.network.mode
        macText = machine.network.mac ?? ""
        forwards = machine.network.forwards
        interfaces = Core.hostNetworkInterfaces()
        if let saved = machine.network.bridgeInterface, !saved.isEmpty {
            if !interfaces.contains(saved) { interfaces.append(saved) }
            bridgeInterface = saved
        } else {
            bridgeInterface = interfaces.first ?? ""
        }
        problems = []
        addError = nil
    }

    private func addForward() {
        let parsed = Phase3Text.parsePortForward(protocolName: newProto, hostText: newHostPort, guestText: newGuestPort)
        if let error = parsed.error {
            addError = error
            return
        }
        let rule = PortForward(protocolName: newProto, host: parsed.host, guest: parsed.guest)
        if forwards.contains(where: { $0.protocolName == rule.protocolName && $0.host == rule.host }) {
            addError = "\(rule.protocolName.uppercased()) port \(rule.host) is already listed."
            return
        }
        addError = nil
        forwards.append(rule)
        newHostPort = ""
        newGuestPort = ""
    }

    private func save() {
        problems = library.setNetwork(machine, to: currentSettings)
    }
}
