// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation

/// What launchd holds for the agent, read from the text of `launchctl print`.
nonisolated enum LaunchdJob: Equatable {
    /// launchd holds no job for the label (`launchctl print` found nothing).
    case none
    /// The job is running.
    case running
    /// launchd tried to start the job and could not: `job state = spawn failed`. Seen on
    /// 2026-11-30 after a build signed with one certificate of the team was replaced by a build
    /// signed with another: launchd took the registration and then answered EX_CONFIG (78) to
    /// every start, every ten seconds, until the agent was unregistered and registered again.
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
    static let registrationsAllowed = 2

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
