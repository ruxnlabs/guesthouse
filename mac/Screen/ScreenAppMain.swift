// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
@preconcurrency import Metal
import Observation
import SwiftUI

/// Standalone guest screen viewer (`Guesthouse.app/Contents/Helpers/guesthouse-screen`).
/// Launched per machine by `Guesthouse` with `--machine <id>` (or positional `<id>`).
@main
final class ScreenAppDelegate: NSObject, NSApplicationDelegate {
    private var pidFilePath: String?
    private var window: NSWindow?

    static func main() {
        setvbuf(stdout, nil, _IOLBF, 0)
        setvbuf(stderr, nil, _IOLBF, 0)
        let app = NSApplication.shared
        let delegate = ScreenAppDelegate()
        app.delegate = delegate
        app.run()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.regular)
        let model = StandaloneScreenModel.shared
        guard let target = Self.parseMachineArg() else {
            fputs("usage: guesthouse-screen --machine <id> [--print-stats] [--quit-after SECONDS]\n", stderr)
            exit(2)
        }
        model.bootstrap(target: target)
        pidFilePath = Self.claimSingleInstance(for: model.targetAgentID ?? target)
        model.startAgentLoop()

        buildMenus()
        let root = ScreenWindow(machineID: model.targetMachineID)
            .environment(model.host)
            .preferredColorScheme(.dark)
        let win = NSWindow(contentViewController: NSHostingController(rootView: root))
        win.title = model.windowTitle
        win.setContentSize(NSSize(width: 1280, height: 760))
        win.isReleasedWhenClosed = false
        win.center()
        win.makeKeyAndOrderFront(nil)
        window = win

        if let seconds = Self.value(after: "--quit-after").flatMap(Double.init) {
            DispatchQueue.main.asyncAfter(deadline: .now() + seconds) {
                NSApp.terminate(nil)
            }
        }
        NSApp.activate(ignoringOtherApps: true)
    }

    private func buildMenus() {
        let mainMenu = NSMenu()
        let appItem = NSMenuItem()
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "Close Window", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        appMenu.addItem(.separator())
        appMenu.addItem(withTitle: "Quit Guesthouse Screen", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appItem.submenu = appMenu
        mainMenu.addItem(appItem)
        NSApp.mainMenu = mainMenu
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    func applicationWillTerminate(_ notification: Notification) {
        if let pidFilePath { try? FileManager.default.removeItem(atPath: pidFilePath) }
        StandaloneScreenModel.shared.closeLink()
    }

    private static func parseMachineArg() -> String? {
        if let val = value(after: "--machine") { return val }
        let args = Array(CommandLine.arguments.dropFirst())
        var skip = false
        for arg in args {
            if skip { skip = false; continue }
            if arg == "--quit-after" { skip = true; continue }
            if arg.hasPrefix("--") { continue }
            return arg
        }
        return nil
    }

    private static func value(after flag: String) -> String? {
        let args = CommandLine.arguments
        guard let i = args.firstIndex(of: flag), i + 1 < args.count else { return nil }
        return args[i + 1]
    }

    private static func claimSingleInstance(for agentID: String) -> String? {
        guard let support = Core.supportFolder else { return nil }
        let runDir = support.appending(path: "Run/\(agentID)", directoryHint: .isDirectory)
        try? FileManager.default.createDirectory(at: runDir, withIntermediateDirectories: true)
        let pidURL = runDir.appending(path: "screen.pid")
        if let existing = try? String(contentsOf: pidURL, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines),
           let pid = Int32(existing), pid > 1, pid != getpid(),
           kill(pid, 0) == 0,
           let running = NSRunningApplication(processIdentifier: pid),
           running.bundleIdentifier == Bundle.main.bundleIdentifier
        {
            running.activate(options: [])
            exit(0)
        }
        try? "\(getpid())\n".write(to: pidURL, atomically: true, encoding: .utf8)
        return pidURL.path(percentEncoded: false)
    }
}

@MainActor @Observable
final class StandaloneScreenModel {
    static let shared = StandaloneScreenModel()

    private(set) var machine: Machine?
    private(set) var targetMachineID = ""
    private(set) var targetAgentID: String?
    private(set) var statuses: [String: MachineStatus] = [:]
    private(set) var shares: [String: ShareStatus] = [:]
    private(set) var connected = false
    private(set) var requestProblem: String?

    @ObservationIgnored private var sessions: [String: ScreenSession] = [:]
    @ObservationIgnored private var link: AgentLink?
    @ObservationIgnored private var nextID = 0
    @ObservationIgnored private var pending: [Int: CheckedContinuation<[String: Any], Never>] = [:]
    @ObservationIgnored private var wasAlive = false
    @ObservationIgnored private var maintaining = false

    var windowTitle: String { machine?.name ?? "Screen" }

    var host: ScreenHost {
        ScreenHost(
            statusOf: { [weak self] m in self?.status(of: m) ?? .off },
            shareOf: { [weak self] m in self?.shares[m.agentID] ?? .off },
            canStartMachine: { [weak self] m in
                guard let self else { return false }
                return m.startable && self.connected && self.status(of: m).state == "off"
            },
            machineByID: { [weak self] id in
                guard let self else { return nil }
                return self.machine?.id == id ? self.machine : nil
            },
            reloadMachines: { [weak self] in self?.reload() },
            sessionFor: { [weak self] m in self?.screenSession(for: m) },
            setOpenSession: { _, _ in },
            fetchFrameSync: { [weak self] service, completion in
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        if let link = self?.link {
                            link.fetchFrameSyncEvent(service: service, completion: completion)
                        } else {
                            completion(nil)
                        }
                    }
                }
            },
            onStart: { [weak self] m in self?.openMainApp() ?? self?.requestStart(m) },
            onShutDown: { [weak self] m in self?.shutDown(m) },
            onReport: { [weak self] _ in _ = self?.openMainApp() },
            requestProblemText: { [weak self] in self?.requestProblem },
            clearRequestProblem: { [weak self] in self?.requestProblem = nil }
        )
    }

    func bootstrap(target: String) {
        reload(matching: target)
    }

    func reload(matching target: String? = nil) {
        let wanted = target ?? (targetAgentID ?? targetMachineID)
        guard let listed = try? Core.listMachines().machines else { return }
        if let found = listed.first(where: { $0.agentID == wanted || $0.id == wanted || $0.name == wanted }) {
            machine = found
            targetMachineID = found.id
            targetAgentID = found.agentID
        }
    }

    func status(of m: Machine) -> MachineStatus {
        statuses[m.agentID] ?? .off
    }

    func screenSession(for m: Machine) -> ScreenSession? {
        guard let service = m.frames else { return nil }
        let key = m.id + "|" + service
        if let known = sessions[key] { return known }
        let session = ScreenSession(
            machine: m,
            service: service,
            fetchFrameSync: { [weak self] svc, completion in
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        if let link = self?.link {
                            link.fetchFrameSyncEvent(service: svc, completion: completion)
                        } else {
                            completion(nil)
                        }
                    }
                }
            }
        )
        sessions[key] = session
        return session
    }

    func startAgentLoop() {
        guard !maintaining else { return }
        maintaining = true
        Task {
            while true {
                if !connected { await connectOnce() }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }

    func closeLink() {
        link?.close()
        link = nil
        connected = false
    }

    func shutDown(_ m: Machine) {
        Task {
            let reply = await ask(["op": "shutdown", "machine": m.agentID])
            if let error = reply["error"] as? String { requestProblem = error }
        }
    }

    private func requestStart(_ m: Machine) {
        let helpers = Bundle.main.executableURL?.deletingLastPathComponent()
        let qemu = helpers?.appending(path: "qemu-system-aarch64").path(percentEncoded: false)
        let pvgHost = helpers?.appending(path: "guesthouse-pvg-host").path(percentEncoded: false)
        let rmhost = helpers?.appending(path: "rmhost").path(percentEncoded: false)
        let share = helpers?.appending(path: "guesthouse-share").path(percentEncoded: false)
        let scale = (NSScreen.main?.backingScaleFactor ?? 2) >= 2 && ScreenPrefs.sharp(m.id, defaults: ScreenPrefs.sharedDefaults) ? 2 : 1
        var req: [String: Any] = ["op": "start", "machine": m.agentID, "scale": scale, "refresh_hz": 60]
        if let qemu, FileManager.default.isExecutableFile(atPath: qemu) { req["qemu"] = qemu }
        if let pvgHost, FileManager.default.isExecutableFile(atPath: pvgHost) { req["pvg_host"] = pvgHost }
        if let rmhost, FileManager.default.isExecutableFile(atPath: rmhost) { req["rmhost"] = rmhost }
        if let share, FileManager.default.isExecutableFile(atPath: share) { req["share_program"] = share }
        Task {
            let reply = await ask(req)
            if let error = reply["error"] as? String { requestProblem = error }
        }
    }

    @discardableResult
    private func openMainApp() -> Void? {
        if let existing = NSRunningApplication.runningApplications(withBundleIdentifier: "com.ruxn.guesthouse").first {
            existing.activate(options: [])
            return ()
        }
        // Helpers/guesthouse-screen -> Contents -> Guesthouse.app
        let appURL = Bundle.main.bundleURL
        if appURL.pathExtension == "app" {
            NSWorkspace.shared.openApplication(at: appURL, configuration: .init())
            return ()
        }
        return nil
    }

    private func connectOnce() async {
        let onLine: @Sendable (String) -> Void = { line in
            Task { @MainActor in StandaloneScreenModel.shared.receive(line) }
        }
        let onClose: @Sendable () -> Void = {
            Task { @MainActor in StandaloneScreenModel.shared.disconnected() }
        }
        let useLaunchd = isSignedBuild() || ProcessInfo.processInfo.environment["GUESTHOUSE_AGENT"] != "socket"
        if useLaunchd {
            let xpc = XPCLink(onLine: onLine, onClose: onClose)
            link = xpc
            let reply = await ask(["op": "list"], timeout: .seconds(2))
            if reply["ok"] as? Bool == true {
                applyList(reply)
                connected = true
                return
            }
            xpc.close()
            link = nil
        }
        if isSignedBuild() { return }
        if let socket = Core.agentSocketPath, let sock = SocketLink(path: socket, onLine: onLine, onClose: onClose) {
            link = sock
            let reply = await ask(["op": "list"], timeout: .seconds(2))
            if reply["ok"] as? Bool == true {
                applyList(reply)
                connected = true
                return
            }
            sock.close()
            link = nil
        }
    }

    private func disconnected() {
        link = nil
        connected = false
        let waiting = pending
        pending.removeAll()
        for (_, cont) in waiting { cont.resume(returning: ["ok": false, "error": "The agent closed."]) }
    }

    private func ask(_ fields: [String: Any], timeout: Duration = .seconds(5)) async -> [String: Any] {
        guard let link else { return ["ok": false, "error": "The agent is not running."] }
        nextID += 1
        let id = nextID
        var req = fields
        req["v"] = 1
        req["id"] = id
        guard let data = try? JSONSerialization.data(withJSONObject: req),
              let line = String(data: data, encoding: .utf8)
        else { return ["ok": false, "error": "Invalid request"] }
        return await withCheckedContinuation { continuation in
            pending[id] = continuation
            link.send(line)
            Task {
                try? await Task.sleep(for: timeout)
                if let late = pending.removeValue(forKey: id) {
                    late.resume(returning: ["ok": false, "error": "The agent did not answer."])
                }
            }
        }
    }

    private func receive(_ line: String) {
        guard let obj = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any] else { return }
        if obj["event"] as? String == "state", let id = obj["machine"] as? String,
           let state = obj["state"] as? String
        {
            let status = MachineStatus(state: state, reason: obj["reason"] as? String)
            statuses[id] = status == .off ? nil : status
            checkStopExit(for: id, status: status)
            return
        }
        if obj["event"] as? String == "share", let id = obj["machine"] as? String,
           let share = ShareStatus(json: obj)
        {
            shares[id] = share.state == .off ? nil : share
            return
        }
        guard let id = obj["id"] as? Int, let cont = pending.removeValue(forKey: id) else { return }
        cont.resume(returning: obj)
    }

    private func applyList(_ obj: [String: Any]) {
        if let list = obj["machines"] as? [[String: Any]] {
            var next: [String: MachineStatus] = [:]
            for entry in list {
                if let name = entry["machine"] as? String, let state = entry["state"] as? String {
                    let st = MachineStatus(state: state, reason: entry["reason"] as? String)
                    next[name] = st
                    if name == targetAgentID, st.isAlive { wasAlive = true }
                }
            }
            statuses = next
        }
        if let list = obj["shares"] as? [[String: Any]] {
            var next: [String: ShareStatus] = [:]
            for entry in list {
                if let name = entry["machine"] as? String, let share = ShareStatus(json: entry) {
                    next[name] = share
                }
            }
            shares = next
        }
    }

    private func checkStopExit(for id: String, status: MachineStatus) {
        guard id == targetAgentID else { return }
        if status.isAlive {
            wasAlive = true
        } else if wasAlive && !status.isAlive {
            NSApp.terminate(nil)
        }
    }
}
