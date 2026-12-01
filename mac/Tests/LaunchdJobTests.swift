// SPDX-License-Identifier: GPL-2.0-or-later
import Testing

struct LaunchdJobTests {
    /// What `launchctl print` gave on 2026-11-30 for the agent that launchd could not start,
    /// after a build signed with another certificate of the same team replaced the old one.
    private let spawnFailed = """
    gui/501/com.ruxn.guesthouse.agent = {
        active count = 0
        state = spawn scheduled
        program = /Applications/Guesthouse.app/Contents/MacOS/guesthouse-agent
        last exit code = 78: EX_CONFIG
        job state = spawn failed
        runs = 3
    }
    """

    private let healthy = """
    gui/501/com.ruxn.guesthouse.agent = {
        active count = 1
        state = running
        program = /Applications/Guesthouse.app/Contents/MacOS/guesthouse-agent
        last exit code = (never exited)
    }
    """

    @Test func aHealthyJobIsRunning() {
        #expect(LaunchdJob.read(healthy) == .running)
    }

    @Test func aJobThatCannotSpawnIsRead() {
        #expect(LaunchdJob.read(spawnFailed) == .spawnFailed)
    }

    @Test func waitingToSpawnOrAnExitCodeAloneIsNotFailing() {
        #expect(LaunchdJob.read("state = spawn scheduled\nlast exit code = 78: EX_CONFIG\n") == .other)
    }

    @Test func noJobIsWhatAFailedPrintMeans() {
        #expect(LaunchdJob.read(nil) == .none)
    }

    @Test func aRunningJobIsLeftAlone() {
        #expect(AgentRecovery.decide(job: .running, registrationsDone: 0) == .leaveAlone)
    }

    @Test func noJobIsRegisteredAgain() {
        #expect(AgentRecovery.decide(job: .none, registrationsDone: 0) == .registerAgain)
    }

    @Test func aJobThatCannotSpawnIsRegisteredAgainUpToTheLimit() {
        for done in 0..<AgentRecovery.registrationsAllowed {
            #expect(AgentRecovery.decide(job: .spawnFailed, registrationsDone: done) == .registerAgain)
        }
        #expect(AgentRecovery.decide(job: .spawnFailed, registrationsDone: AgentRecovery.registrationsAllowed) == .giveUp)
    }

    @Test func theSeparateUnregisterIsReadFromWhatItPrinted() {
        #expect(LaunchdJob.unregisterWorked("agent: unregistered\n"))
        #expect(!LaunchdJob.unregisterWorked("agent: not unregistered: Operation not permitted\n"))
        #expect(!LaunchdJob.unregisterWorked(""))
        #expect(!LaunchdJob.unregisterWorked(nil))
    }

    @Test func theMessageSaysWhatToTry() {
        let text = Problem.agentWontStart.message
        #expect(text.contains("Open Guesthouse again"))
        #expect(text.contains("install it again"))
    }

    @Test func aJobThatCannotStartIsGivenTimeBeforeTheLaterRegistrations() {
        // The first at once; the later ones after macOS has had time to drop its old record.
        #expect(AgentRecovery.pause(job: .spawnFailed, registrationsDone: 0) == .zero)
        #expect(AgentRecovery.pause(job: .spawnFailed, registrationsDone: 1) == .seconds(20))
        #expect(AgentRecovery.pause(job: .spawnFailed, registrationsDone: 2) == .seconds(40))
        // A job that is not there has no record to wait out.
        #expect(AgentRecovery.pause(job: .none, registrationsDone: 2) == .zero)
    }
}
