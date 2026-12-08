// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

/// One extra virtual NVMe disk attached to a machine.
nonisolated struct ExtraDisk: Codable, Hashable, Identifiable {
    var path: String
    var label: String?
    var readOnly: Bool

    var id: String { path }

    enum CodingKeys: String, CodingKey {
        case path, label
        case readOnly = "read_only"
    }

    init(path: String, label: String? = nil, readOnly: Bool = false) {
        self.path = path
        self.label = label
        self.readOnly = readOnly
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        path = try c.decode(String.self, forKey: .path)
        label = try c.decodeIfPresent(String.self, forKey: .label)
        readOnly = try c.decodeIfPresent(Bool.self, forKey: .readOnly) ?? false
    }
}

/// One loopback port-forwarding rule (`127.0.0.1:host -> guest:guest`).
nonisolated struct PortForward: Codable, Hashable, Identifiable {
    var protocolName: String
    var host: Int
    var guest: Int

    var id: String { "\(protocolName):\(host)->\(guest)" }

    enum CodingKeys: String, CodingKey {
        case protocolName = "protocol"
        case host, guest
    }
}

/// Per-machine networking settings in `machine.json`.
nonisolated struct NetworkSettings: Codable, Hashable {
    var mode: String
    var mac: String?
    var forwards: [PortForward]
    var bridgeInterface: String?

    enum CodingKeys: String, CodingKey {
        case mode, mac, forwards
        case bridgeInterface = "bridge_interface"
    }

    init(mode: String = "nat", mac: String? = nil, forwards: [PortForward] = [], bridgeInterface: String? = nil) {
        self.mode = mode
        self.mac = mac
        self.forwards = forwards
        self.bridgeInterface = bridgeInterface
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        mode = try c.decodeIfPresent(String.self, forKey: .mode) ?? "nat"
        mac = try c.decodeIfPresent(String.self, forKey: .mac)
        forwards = try c.decodeIfPresent([PortForward].self, forKey: .forwards) ?? []
        bridgeInterface = try c.decodeIfPresent(String.self, forKey: .bridgeInterface)
    }
}

/// One machine, as the core lists it.
nonisolated struct Machine: Decodable, Identifiable, Hashable {
    /// The machine's folder name: how the agent names it.
    let agentID: String
    let name: String
    let kind: String
    let cores: Int
    let memoryMB: Int
    let disk: String
    /// The bootstrap name the machine's screen is published under, if any.
    let frames: String?
    /// The QMP socket that takes the machine's input, if any.
    let qmp: String?
    /// The socket of a Linux or Windows machine's clipboard port, if the agent starts it.
    let clipboard: String?
    let state: String
    let folder: String
    /// Whether the agent can start it: its machine.json names the firmware files.
    let startable: Bool
    /// The display modes the device offers, as `1024x768@60`, the first being the one it
    /// starts in. Empty when the app does not start the machine.
    let modes: [String]
    /// Whether the person allowed other devices to view this machine's screen.
    let remoteView: Bool
    /// Whether `ruxn-mcp` may capture screenshots and send input to this machine.
    let allowMcp: Bool
    /// Whether the person turned on sharing copied text with this machine (off unless they did).
    let clipboardShared: Bool
    /// Whether the machine's sound plays on the Mac (on unless the person turned it off).
    let sound: Bool
    /// Whether the machine starts when Guesthouse opens at login.
    let startWithPC: Bool
    /// Where the graphics device lives: `guarded` (its own process) or `qemu` (QEMU's own).
    let graphics: String
    /// The port the screen is shared on, once one has been chosen.
    let remotePort: Int?
    /// A Linux machine's way to the GPU, `pvg` or `kosm`, when its machine.json names one. Without
    /// it the guest is not told and keeps its own, which is `pvg` unless changed in the guest.
    let guestGraphics: String?
    /// Whether a Linux machine gives the memory its guest does not use back to the Mac
    /// (`memory_give_back` in its machine.json): its start then needs only a base part free.
    let memoryGiveBack: Bool
    /// Host folder shared with this machine, if any.
    let sharedFolder: String?
    /// Whether the shared folder is read-only to the guest.
    let sharedFolderReadOnly: Bool
    /// In-guest WebDAV URL for a Windows machine with a shared folder.
    let shareAddress: String?
    /// Whether each start runs on disposable clones so changes are discarded on stop.
    let throwaway: Bool
    /// Whether this throwaway copy deletes itself once a run finishes and stops.
    let deleteWhenStopped: Bool
    /// Whether an automatic snapshot is taken before risky changes.
    let autoSnapshot: Bool
    /// Custom folder where the main disk image lives, if chosen.
    let diskFolder: String?
    /// Extra NVMe virtual disks attached to this machine.
    let extraDisks: [ExtraDisk]
    /// Per-machine networking settings (`nat` / `none` / `bridged`, custom MAC, port forwards).
    let network: NetworkSettings
    /// Socket of the virtio-serial guest agent port, when started by the agent.
    let guestAgent: String?
    /// Saved Remote Desktop enabled flag (`remote-access.json`) for Windows machines.
    let remoteDesktop: Bool?
    /// Saved SSH enabled flag (`remote-access.json`) for Windows or Linux machines.
    let ssh: Bool?
    /// Whether virtual TPM 2.0 (`swtpm`) is enabled in the machine spec.
    let tpm: Bool
    /// Whether UEFI Secure Boot template firmware is enabled in the machine spec.
    let secureBoot: Bool

    /// The way to the GPU the app shows for a Linux machine: what its file says, else `pvg`.
    var shownGuestGraphics: String { guestGraphics ?? "pvg" }

    var id: String { folder }

    enum CodingKeys: String, CodingKey {
        case name, kind, cores, disk, frames, qmp, clipboard, state, folder, startable, modes
        case remoteView = "remote_view"
        case allowMcp = "allow_mcp"
        case clipboardShared = "clipboard_shared"
        case sound
        case startWithPC = "start_with_pc"
        case graphics
        case remotePort = "remote_port"
        case guestGraphics = "guest_graphics"
        case memoryGiveBack = "memory_give_back"
        case sharedFolder = "shared_folder"
        case sharedFolderReadOnly = "shared_folder_read_only"
        case shareAddress = "share_address"
        case throwaway
        case deleteWhenStopped = "delete_when_stopped"
        case autoSnapshot = "auto_snapshot"
        case diskFolder = "disk_folder"
        case extraDisks = "extra_disks"
        case network
        case guestAgent = "guest_agent"
        case remoteDesktop = "remote_desktop"
        case ssh
        case tpm
        case secureBoot = "secure_boot"
        case agentID = "id"
        case memoryMB = "memory_mb"
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        agentID = try container.decode(String.self, forKey: .agentID)
        name = try container.decode(String.self, forKey: .name)
        kind = try container.decode(String.self, forKey: .kind)
        cores = try container.decode(Int.self, forKey: .cores)
        memoryMB = try container.decode(Int.self, forKey: .memoryMB)
        disk = try container.decode(String.self, forKey: .disk)
        frames = try container.decodeIfPresent(String.self, forKey: .frames)
        qmp = try container.decodeIfPresent(String.self, forKey: .qmp)
        clipboard = try container.decodeIfPresent(String.self, forKey: .clipboard)
        state = try container.decode(String.self, forKey: .state)
        folder = try container.decode(String.self, forKey: .folder)
        startable = try container.decode(Bool.self, forKey: .startable)
        modes = try container.decode([String].self, forKey: .modes)
        remoteView = try container.decode(Bool.self, forKey: .remoteView)
        clipboardShared = try container.decode(Bool.self, forKey: .clipboardShared)
        sound = try container.decode(Bool.self, forKey: .sound)
        startWithPC = try container.decodeIfPresent(Bool.self, forKey: .startWithPC) ?? false
        graphics = try container.decode(String.self, forKey: .graphics)
        remotePort = try container.decodeIfPresent(Int.self, forKey: .remotePort)
        guestGraphics = try container.decodeIfPresent(String.self, forKey: .guestGraphics)
        memoryGiveBack = try container.decodeIfPresent(Bool.self, forKey: .memoryGiveBack) ?? false
        sharedFolder = try container.decodeIfPresent(String.self, forKey: .sharedFolder)
        sharedFolderReadOnly = try container.decodeIfPresent(Bool.self, forKey: .sharedFolderReadOnly) ?? false
        shareAddress = try container.decodeIfPresent(String.self, forKey: .shareAddress)
        throwaway = try container.decodeIfPresent(Bool.self, forKey: .throwaway) ?? false
        deleteWhenStopped = try container.decodeIfPresent(Bool.self, forKey: .deleteWhenStopped) ?? false
        autoSnapshot = try container.decodeIfPresent(Bool.self, forKey: .autoSnapshot) ?? false
        diskFolder = try container.decodeIfPresent(String.self, forKey: .diskFolder)
        extraDisks = try container.decodeIfPresent([ExtraDisk].self, forKey: .extraDisks) ?? []
        network = try container.decodeIfPresent(NetworkSettings.self, forKey: .network) ?? NetworkSettings()
        guestAgent = try container.decodeIfPresent(String.self, forKey: .guestAgent)
        remoteDesktop = try container.decodeIfPresent(Bool.self, forKey: .remoteDesktop)
        ssh = try container.decodeIfPresent(Bool.self, forKey: .ssh)
        tpm = try container.decodeIfPresent(Bool.self, forKey: .tpm) ?? false
        secureBoot = try container.decodeIfPresent(Bool.self, forKey: .secureBoot) ?? false
        allowMcp = try container.decodeIfPresent(Bool.self, forKey: .allowMcp) ?? false
    }
}

/// A folder in the machines folder that the core could not read as a machine.
nonisolated struct SkippedFolder: Decodable {
    let folder: String
    let reason: String
}

nonisolated struct CoreError: Error, LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

/// The Rust core's C interface, in Swift types.
nonisolated enum Core {
    static var version: String {
        String(cString: guesthouse_core_version())
    }

    /// The agent's Unix socket, in the support folder.
    static var agentSocketPath: String? {
        guard let text = guesthouse_agent_socket_path() else { return nil }
        defer { guesthouse_string_free(text) }
        return String(cString: text)
    }

    /// The folder the app keeps its machines, run folders and the agent's socket in.
    static var supportFolder: URL? {
        agentSocketPath.map { URL(filePath: $0).deletingLastPathComponent() }
    }

    static var machinesFolder: URL? {
        guard let text = guesthouse_machines_folder() else { return nil }
        defer { guesthouse_string_free(text) }
        return URL(filePath: String(cString: text), directoryHint: .isDirectory)
    }

    /// The machines in the default machines folder, and the folders that could not be read.
    static func listMachines() throws -> (machines: [Machine], skipped: [SkippedFolder]) {
        guard let text = guesthouse_machine_list(nil) else {
            throw CoreError(message: "The core gave no answer.")
        }
        defer { guesthouse_string_free(text) }
        let answer = try JSONDecoder().decode(ListAnswer.self, from: Data(String(cString: text).utf8))
        if let error = answer.error {
            throw CoreError(message: error)
        }
        return (answer.machines ?? [], answer.skipped ?? [])
    }

    /// Either a listing or an error, as `guesthouse_machine_list` answers.
    private struct ListAnswer: Decodable {
        let machines: [Machine]?
        let skipped: [SkippedFolder]?
        let error: String?
    }
}
