// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// What launchd holds for the agent, read from the text of `launchctl print`.
nonisolated enum LaunchdJob: Equatable {
    /// launchd holds no job for the label (`launchctl print` found nothing).
    case none
    /// The job is running.
    case running
    /// launchd tried to start the job and could not: `job state = spawn failed`, last exit
    /// reason `OS_REASON_CODESIGNING`, exit code EX_CONFIG (78), on every start. Seen on
    /// 2026-11-30 when a build signed with one kind of certificate replaced a build signed with
    /// the other (Apple Development and Developer ID): launchd kept the old job's launch
    /// constraint (signing identifier, validation category, team identifier) and the new
    /// executable did not meet it. Two builds signed alike do not do this. Registering again
    /// mends it only once macOS has thrown out its own old record of the agent, which it does
    /// by itself a while after the first failed start (`AgentRecovery.pause`).
        case spawnFailed
    /// A job that is there and is neither running nor failing to start (waiting for a
    /// connection, say). It is left alone: it may have machines.
    case other

    /// Reads the output of `launchctl print gui/UID/LABEL`; nil when the command failed, which
    /// is what it does when launchd has no such job. Only a line that is exactly
    /// `job state = spawn failed` counts as failing: `state = spawn scheduled` and a last exit
    /// code of 78 are what an agent that is merely waiting to start may show too.
    static func read(_ printed: String?) -> LaunchdJob {
        guard let printed else { return .none }
        let lines = printed.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
        if lines.contains("job state = spawn failed") { return .spawnFailed }
        if lines.contains("state = running") || lines.contains("job state = running") { return .running }
        return .other
    }
}

/// What to do about an agent that did not answer after launchd was given it.
nonisolated enum AgentRecovery: Equatable {
    /// Nothing is wrong with launchd's side that registering again would mend.
    case leaveAlone
    /// Take the registration out and make it again.
    case registerAgain
    /// Registering again did not help: tell the person.
    case giveUp

    /// How many times in a row the app registers the agent again before it tells the person.
    static let registrationsAllowed = 3

    /// How long to wait before the next registration when launchd's job cannot start. macOS keeps
    /// its own record of the agent with the old build's signing, and a registration made while
    /// that record stands gets the old constraint back and fails again. macOS throws the record
    /// out by itself some time after the first failed start (16 seconds after, on 2026-11-30,
    /// seen as `invalidateLaunchItem` in backgroundtaskmanagementd's log), and only a
    /// registration made after that starts the agent. So the first is tried at once, in case
    /// the record is already gone, and the later ones are given time.
    static func pause(job: LaunchdJob, registrationsDone: Int) -> Duration {
        guard job == .spawnFailed, registrationsDone > 0 else { return .zero }
        return .seconds(20 * registrationsDone)
    }

    /// `registrationsDone` counts those made since the agent last answered.
    static func decide(job: LaunchdJob, registrationsDone: Int) -> AgentRecovery {
        switch job {
        case .running, .other:
            return .leaveAlone
        case .none, .spawnFailed:
            return registrationsDone < registrationsAllowed ? .registerAgain : .giveUp
        }
    }
}

nonisolated extension LaunchdJob {
    /// Whether what `--unregister-agent` printed says the agent was taken out of launchd; nil
    /// (the process did not end well) and any other line say it was not.
    static func unregisterWorked(_ printed: String?) -> Bool {
        guard let printed else { return false }
        return printed.split(whereSeparator: \.isNewline).contains { $0.trimmingCharacters(in: .whitespaces) == "agent: unregistered" }
    }
}
