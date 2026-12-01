// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import ServiceManagement
import os

/// Getting an agent to talk to: registered with launchd, or started by the app itself.
nonisolated enum AgentLauncher {
    /// The switch between the two ways. On, the app registers the agent with launchd
    /// (`SMAppService`) and reaches it over XPC, and falls back to the second way if that does
    /// not work. Off, it only ever starts the agent itself. `GUESTHOUSE_AGENT=socket` in the
    /// environment turns it off for one run. A Developer ID-signed build has only the first way.
    static let preferLaunchd = isSignedBuild() || ProcessInfo.processInfo.environment["GUESTHOUSE_AGENT"] != "socket"

    private static let plistName = "com.ruxn.guesthouse.agent.plist"
    private static let log = Logger(subsystem: "com.ruxn.guesthouse", category: "agent")

    enum Registration {
        case ready
        case failed(String)
    }

    /// Registers the launchd agent, if it is not yet.
    static func registerWithLaunchd() -> Registration {
        let service = SMAppService.agent(plistName: plistName)
        if service.status == .notRegistered || service.status == .notFound {
            do {
                try service.register()
            } catch {
                return .failed("launchd would not register the agent: \(error.localizedDescription)")
            }
        }
        switch service.status {
        case .enabled:
            return .ready
        case .requiresApproval:
            return .failed("the agent waits for approval in System Settings, Login Items")
        default:
            return .failed("launchd does not know the agent (status \(service.status.rawValue))")
        }
    }

    /// The launchd label of the agent, which is also its mach service.
    private static let label = "com.ruxn.guesthouse.agent"

    /// What launchd holds for the agent now (`launchctl print`).
    static func job() async -> LaunchdJob {
        LaunchdJob.read(await output("/bin/launchctl", ["print", "gui/\(getuid())/\(label)"]))
    }

    /// Takes the agent's registration out and makes it again, for a job that is not there (taken
    /// out by hand, or left from a copy of the app that is gone) or cannot start (see
    /// `LaunchdJob.spawnFailed`). `AgentRecovery` decides when; a running job is never touched,
    /// it may have machines. Says whether there is a fresh registration to try.
    ///
    /// The registration is taken out by a second process, the app's own executable run with
    /// `--unregister-agent`, because that is how it was done each time it worked. What decides
    /// whether the new registration starts the agent is when it is made, not who takes the old
    /// one out: on 2026-11-30 three versions of this function, taking it out in this process and
    /// in a separate one, each registered again within seconds of the first failure and each got
    /// the old launch constraint back (`launchctl print`: `LWCR` with the signing identifier, the
    /// validation category and the team identifier, and `needs LWCR update`). The same steps
    /// made after backgroundtaskmanagementd had logged `invalidateLaunchItem` for the agent, 16
    /// seconds after the first failed start, worked four times out of four. `AgentRecovery.pause`
    /// is that wait. The constraint goes stale when the kind of certificate changes (Apple
    /// Development to Developer ID, or back), not between two builds signed alike.
    static func registerAgain(because job: LaunchdJob) async -> Bool {
        let report = await output(Bundle.main.executableURL?.path(percentEncoded: false) ?? "", ["--unregister-agent"])
        if !LaunchdJob.unregisterWorked(report) {
            log.notice("the separate unregister did not say it worked: \(report ?? "it did not end well", privacy: .public)")
        }
        // The new registration is made only once launchd holds no job for the agent.
        if await !jobGone(within: 5) {
            _ = await run("/bin/launchctl", ["bootout", "gui/\(getuid())/\(label)"])
            guard await jobGone(within: 5) else {
                log.error("launchd kept the agent's old job after it was unregistered")
                return false
            }
        }
        guard case .ready = registerWithLaunchd() else { return false }
        log.notice("launchd's job for the agent was \(String(describing: job), privacy: .public); registered it again")
        return true
    }

    /// Waits for launchd to hold no job for the agent, and says whether that came.
    private static func jobGone(within seconds: Int) async -> Bool {
        for _ in 0..<(seconds * 5) {
            if await self.job() == .none { return true }
            try? await Task.sleep(for: .milliseconds(200))
        }
        return await self.job() == .none
    }

    /// Ends an agent that has nothing running, so this app's own can take its place: it is taken
    /// out of launchd (this bundle's registration, then whatever job holds the label, which may
    /// be another bundle's) and, if it was not launchd's, sent SIGTERM. Waits for it to be gone,
    /// and says so if it is not. It never sends SIGKILL.
    static func retire(pid: Int32) async -> Bool {
        let service = SMAppService.agent(plistName: plistName)
        try? await service.unregister()
        if await run("/bin/launchctl", ["print", "gui/\(getuid())/\(label)"]) {
            _ = await run("/bin/launchctl", ["bootout", "gui/\(getuid())/\(label)"])
        }
        if await gone(pid, within: 3) { return true }
        if pid > 1 { kill(pid, SIGTERM) }
        return await gone(pid, within: 5)
    }

    private static func gone(_ pid: Int32, within seconds: Int) async -> Bool {
        for _ in 0..<(seconds * 10) {
            if pid <= 1 || (kill(pid, 0) != 0 && errno == ESRCH) { return true }
            try? await Task.sleep(for: .milliseconds(100))
        }
        return pid <= 1 || (kill(pid, 0) != 0 && errno == ESRCH)
    }

    /// Runs a program and returns what it printed, or nil when it did not end well.
    private static func output(_ program: String, _ arguments: [String]) async -> String? {
        await withCheckedContinuation { continuation in
            let process = Process()
            process.executableURL = URL(filePath: program)
            process.arguments = arguments
            let pipe = Pipe()
            process.standardOutput = pipe
            process.standardError = FileHandle.nullDevice
            // Read to the end first, so a long listing cannot fill the pipe and block the program.
            do { try process.run() } catch { continuation.resume(returning: nil); return }
            let data = pipe.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            continuation.resume(returning: process.terminationStatus == 0 ? String(decoding: data, as: UTF8.self) : nil)
        }
    }

    /// Runs a program and says whether it ended well.
    private static func run(_ program: String, _ arguments: [String]) async -> Bool {
        await withCheckedContinuation { continuation in
            let process = Process()
            process.executableURL = URL(filePath: program)
            process.arguments = arguments
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            process.terminationHandler = { continuation.resume(returning: $0.terminationStatus == 0) }
            do { try process.run() } catch { continuation.resume(returning: false) }
        }
    }

    /// Takes the agent out of launchd again: for `--unregister-agent`.
    static func unregisterFromLaunchd() -> String {
        let service = SMAppService.agent(plistName: plistName)
        do {
            try service.unregister()
            return "unregistered"
        } catch {
            return "not unregistered: \(error.localizedDescription)"
        }
    }

    /// Starts the agent as a process of its own that goes on when the app quits: its own
    /// session, standard output and error in `agent.log` beside the socket. Returns why it
    /// could not, if it could not.
    static func startDetached(supportFolder: URL) -> String? {
        let agent = Bundle.main.bundleURL.appending(path: "Contents/MacOS/guesthouse-agent").path(percentEncoded: false)
        try? FileManager.default.createDirectory(at: supportFolder, withIntermediateDirectories: true)
        let logPath = supportFolder.appending(path: "agent.log").path(percentEncoded: false)

        var actions: posix_spawn_file_actions_t?
        posix_spawn_file_actions_init(&actions)
        defer { posix_spawn_file_actions_destroy(&actions) }
        posix_spawn_file_actions_addopen(&actions, 0, "/dev/null", O_RDONLY, 0)
        posix_spawn_file_actions_addopen(&actions, 1, logPath, O_WRONLY | O_CREAT | O_APPEND, 0o644)
        posix_spawn_file_actions_adddup2(&actions, 1, 2)

        var attributes: posix_spawnattr_t?
        posix_spawnattr_init(&attributes)
        defer { posix_spawnattr_destroy(&attributes) }
        posix_spawnattr_setflags(&attributes, Int16(POSIX_SPAWN_SETSID))

        var pid: pid_t = 0
        let arguments = [agent, "--socket"]
        let argv: [UnsafeMutablePointer<CChar>?] = arguments.map { strdup($0) } + [nil]
        defer { argv.forEach { free($0) } }
        let result = posix_spawn(&pid, agent, &actions, &attributes, argv, environ)
        if result != 0 {
            return "cannot start \(agent): \(String(cString: strerror(result)))"
        }
        log.info("Started the agent as pid \(pid)")
        return nil
    }
}
