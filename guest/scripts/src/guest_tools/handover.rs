//! Whole updates, start by start: from the program an older release left to the one a start brings, and
//! from the task that ran the agent before the service. After each step the guest has to have exactly
//! one agent, whatever the new program does and wherever the power goes.

use super::*;

const OLD_AGENT: &str = "guesthouse-agent-000000000000.exe";

/// PowerShell for a guest whose service has a program that knows the files which say whose turn it is.
const KNOWS_THE_FILES: &str = "foreach ($file in [IO.Directory]::GetFiles($programs, '*.exe')) { [IO.File]::WriteAllText($file, 'program 5') }
    End-Process $global:services['GuesthouseAgent'].ProcessId
    Start-Service 'GuesthouseAgent'";

/// A guest as 0.20 to 0.22 left it: the service with a copy of that release's program, its helper, and the
/// script that was the agent before still beside it.
pub(super) fn older_guest(tools: &Tools) -> Guest {
    tools.write(&[
        ("Program Files/Guesthouse/guesthouse-guest.exe", "program 0"),
        ("Program Files/Guesthouse/guesthouse-agent-000000000000.exe", "program 0"),
        ("Program Files/Guesthouse/guesthouse-session-000000000000.exe", "program 0"),
        ("Program Files/Guesthouse/agent.ps1", "the script agent"),
        ("Program Files/Guesthouse/session.ps1", "throw 'the older session.ps1'"),
        ("Program Files/Guesthouse/handover.ps1", "throw 'the older handover.ps1'"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    Guest { service: true, entry_version: Some("0.22.0"), ..Guest::default() }
}

/// The step ends with one agent, and it is this one's.
fn one_agent(said: &Said, number: usize, whose: &str) {
    let agents = facts(said, number, "agent");
    assert!(
        agents.len() == 1 && agents[0].starts_with(&format!("of {whose}")),
        "step {number}: {agents:?} {said}"
    );
}

fn has_file(said: &Said, number: usize, name: &str) -> bool {
    facts(said, number, "file").iter().any(|file| file.ends_with(&format!("/{name}")))
}

#[test]
fn an_older_release_goes_over_to_the_new_program() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let said = tools.story(&guest, &[Start(&FIRST), HandOver, Start(&FIRST), Start(&FIRST), Restart]);

    // The start only gets things ready: the older service runs on.
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    assert_eq!(
        facts(&said, 0, "service"),
        [format!("GuesthouseAgent {OLD_AGENT} Automatic Running")],
        "{said}"
    );
    one_agent(&said, 0, &format!("GuesthouseAgent {OLD_AGENT}"));
    assert!(has_file(&said, 0, "agent.ps1") && has_file(&said, 0, OLD_AGENT), "{said}");
    let task = did(&said).into_iter().find(|line| line.starts_with("made the task")).unwrap();
    let wanted = "made the task guesthouse-handover for S-1-5-18 ServiceAccount Highest, batteries True True, 10 minutes";
    assert_eq!(task, wanted, "{said}");

    let new = made(&tools, "guesthouse-agent").remove(0);
    assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
    assert_eq!(facts(&said, 1, "service"), [format!("GuesthouseAgent {new} Automatic Running")], "{said}");
    one_agent(&said, 1, &format!("GuesthouseAgent {new}"));
    assert!(!has_file(&said, 1, OLD_AGENT) && has_file(&said, 1, "agent.ps1"), "{said}");
    assert!(facts(&said, 1, "task").is_empty(), "the host waits for its task to go: {said}");
    // The older program goes only once the disk has the service naming the new one.
    let did = facts(&said, 1, "did");
    let flushed =
        did.iter().find(|line| line.starts_with("flushed")).unwrap_or_else(|| panic!("no flush: {said}"));
    assert_eq!(*flushed, format!("flushed with GuesthouseAgent running {new} and there: {OLD_AGENT} {new}"));
    assert_eq!(*did.last().unwrap(), "took away the task guesthouse-handover", "{said}");

    let third = answer_of(&said, 2);
    assert!(
        third.starts_with("tools current; took away agent.ps1; the session helper is new (agent "),
        "{said}"
    );
    assert!(facts(&said, 2, "did").contains(&"asked the session's helper to quit"), "{said}");
    assert!(!has_file(&said, 2, "guesthouse-session-000000000000.exe"), "{said}");
    assert!(answer_of(&said, 3).starts_with("tools current (agent "), "{said}");
    one_agent(&said, 4, &format!("GuesthouseAgent {new}"));
}

/// A program that doesn't work leaves the older one running, as often as it is tried, and a good one is
/// taken after it.
#[test]
fn a_program_that_never_listens_leaves_the_older_one_running() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let broken = with_program("broken program 1");
    let good = with_program("program 2");
    let steps =
        [Start(&broken), HandOver, Start(&broken), HandOver, Restart, Start(&good), HandOver, Start(&good)];
    let guest = Guest { more: KNOWS_THE_FILES, ..guest };
    let said = tools.story(&guest, &steps);
    for number in 0..5 {
        one_agent(&said, number, &format!("GuesthouseAgent {OLD_AGENT}"));
        assert_eq!(
            facts(&said, number, "service"),
            [format!("GuesthouseAgent {OLD_AGENT} Automatic Running")],
            "{said}"
        );
        assert!(has_file(&said, number, "agent.ps1"), "{said}");
    }
    for number in [0, 2] {
        assert!(answer_of(&said, number).starts_with("handing over"), "{said}");
        assert!(
            answer_of(&said, number + 1).ends_with(
                " FAILED: the new program's agent did not listen within 1 s; the service runs the program it had"
            ),
            "{said}"
        );
    }
    assert!(answer_of(&said, 6).ends_with(" handed over"), "{said}");
    let new = made(&tools, "guesthouse-agent");
    assert_eq!(new.len(), 1, "the broken one's copy is gone too: {new:?}");
    one_agent(&said, 6, &format!("GuesthouseAgent {}", new[0]));
    assert!(
        answer_of(&said, 7).starts_with("tools current; took away agent.ps1; the session helper is new"),
        "{said}"
    );
}

/// Stopping the service would end what runs for the host. Another process with that word is no worker.
#[test]
fn a_command_that_runs_for_the_host_puts_the_change_off() {
    if shell().is_none() {
        return;
    }
    let good = with_program("program 2");
    let worker = "$own = Join-Path $programs 'guesthouse-guest.exe'
        [void](New-Process $own \"`\"$own`\" exec-worker guesthouse-exec-0\" 4)";
    let another = "$own = Join-Path $programs 'guesthouse-guest.exe'
        [void](New-Process $own \"`\"$own`\" viewer exec-worker 0\" 4)";
    for more in [worker, another] {
        let tools = Tools::new();
        let guest = Guest { more, ..older_guest(&tools) };
        let said = tools.story(&guest, &[Start(&good), HandOver]);
        let ended = answer_of(&said, 1);
        if more == another {
            assert!(ended.ends_with(" handed over"), "{said}");
            continue;
        }
        let why = " FAILED: a command of the host's still ran after 1 s, so this waits for a later start; the service runs the program it had";
        assert!(ended.ends_with(why), "{said}");
        one_agent(&said, 1, &format!("GuesthouseAgent {OLD_AGENT}"));
        let did = facts(&said, 1, "did");
        assert!(!did.iter().any(|did| did.starts_with("stopped the service")), "{said}");
    }
}

/// An agent keeps its file open while it serves. The hand-over has both for as long as an agent could be ended
/// with something of the host's, on trial too, and leaves neither.
#[test]
fn no_agent_serves_from_before_the_service_stops_until_the_new_one_listens() {
    if shell().is_none() {
        return;
    }
    // Says before each change of a service whether another could open the two files then.
    let watch = "$global:change = ${function:Change}
        function Change([string]$What) {
            if ($What -like '*the service*') { $global:did.Add(\"turn $(Test-Shut 'handover.lock') $(Test-Shut 'agent.lock') as it $What\") }
            & $global:change $What
        }";
    for (program, ends) in
        [("program 2", " handed over"), ("broken program 2", "the service runs the program it had")]
    {
        let tools = Tools::new();
        let more = Box::leak(format!("{KNOWS_THE_FILES}\n{watch}").into_boxed_str());
        let guest = Guest { more, ..older_guest(&tools) };
        let files = with_program(program);
        let said = tools.story(&guest, &[Start(&files), HandOver]);
        assert!(answer_of(&said, 1).ends_with(ends), "{said}");
        let did = facts(&said, 1, "did");
        let turns: Vec<_> = did.iter().filter(|did| did.starts_with("turn ")).collect();
        let started = turns.iter().filter(|did| did.contains("started the service")).count();
        assert!(turns.len() >= 5 && started == 2, "{said}");
        assert!(turns.iter().all(|did| did.starts_with("turn True True ")), "{said}");
        // The agent that stays serves again.
        assert!(!has_file(&said, 1, "handover.lock") && !has_file(&said, 1, "waiting.lock"), "{said}");
        assert!(has_file(&said, 1, "agent.lock"), "{said}");
    }
}

/// The agent ends itself when it has nothing to do. Until then it is not ended, however long that takes, and a
/// later start hands over: a script of the host's shows nowhere as a command does.
#[test]
fn an_agent_that_works_for_the_host_is_never_ended() {
    if shell().is_none() {
        return;
    }
    let good = with_program("program 2");
    let still = "the agent still worked for the host";
    for (knows, why) in [(KNOWS_THE_FILES, still), ("", "no agent was waiting")] {
        for ends in [false, true] {
            // It is busy until the third look, or for all of the first hand-over.
            let until = if ends { "$global:looks -lt 3" } else { "-not $global:restarted" };
            let more = format!(
                "{knows}\n$global:looks = 0\n$global:isBusy = {{ $global:looks++; {until} }}
                $global:begin = ${{function:Start-Step}}
                function Start-Step([string]$Name) {{ if ($Name -eq 'restart') {{ $global:restarted = $true }}; & $global:begin $Name }}"
            );
            let tools = Tools::new();
            let guest = Guest { more: Box::leak(more.into_boxed_str()), ..older_guest(&tools) };
            let steps = [Start(&good), HandOver, Restart, Start(&good), HandOver];
            let said = tools.story(&guest, &steps[..if ends { 4 } else { 5 }]);
            if ends {
                assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
                assert!(answer_of(&said, 3).starts_with("tools current"), "{said}");
                continue;
            }
            let put_off = format!(
                " FAILED: {why} after 1 s, so this waits for a later start; the service runs the program it had"
            );
            assert!(answer_of(&said, 1).ends_with(&put_off), "{said}");
            let did = facts(&said, 1, "did");
            assert_eq!(did, ["took away the task guesthouse-handover"], "it touched nothing: {said}");
            one_agent(&said, 1, &format!("GuesthouseAgent {OLD_AGENT}"));
            assert!(answer_of(&said, 4).ends_with(" handed over"), "{said}");
            one_agent(&said, 4, &format!("GuesthouseAgent {}", made(&tools, "guesthouse-agent")[0]));
        }
    }
}

/// With no agent that waits, one of an older program could come at any moment and take something. So a new
/// program that doesn't work leaves the older one's own copy alone, as that never waits.
#[test]
fn an_older_program_that_stays_is_not_handed_over() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let (broken, good) = (with_program("broken program 1"), with_program("program 2"));
    let said = tools
        .story(&guest, &[Start(&broken), HandOver, Start(&good), HandOver, Restart, Start(&good), HandOver]);
    for number in [1, 3] {
        assert!(answer_of(&said, number).contains(" FAILED: no agent was waiting after 1 s"), "{said}");
        one_agent(&said, number, &format!("GuesthouseAgent {OLD_AGENT}"));
        assert!(!facts(&said, number, "did").iter().any(|did| did.contains("the service")), "{said}");
    }
    // A start of Windows runs the program that is there now, which knows the files.
    assert!(answer_of(&said, 6).ends_with(" handed over"), "{said}");
}

/// The service has the agent, starts it by itself and has it running, and the task from before the service is
/// still there, as it is when Windows didn't let the hand-over take it away.
fn guest_with_a_leftover_task(tools: &Tools) -> Guest {
    let arguments = "-NoProfile -ExecutionPolicy Bypass -Command \"if ((Get-Service -Name GuesthouseAgent \
        -ErrorAction SilentlyContinue).StartType -eq 'Automatic') { exit }; & 'PROGRAMS/agent.ps1'\"";
    Guest { task: Some(("powershell.exe", arguments)), ..older_guest(tools) }
}

fn with_more(more: &str) -> &'static str {
    Box::leak(format!("{KNOWS_THE_FILES}\n{more}").into_boxed_str())
}

/// Whatever the service is set to, without the turn it stays as it is, with what runs in it.
#[test]
fn a_running_service_is_not_touched_for_a_leftover_task_without_the_turn() {
    if shell().is_none() {
        return;
    }
    let good = with_program("program 2");
    for starts in ["Automatic", "Manual", "Disabled"] {
        let tools = Tools::new();
        let more = with_more(&format!(
            "$global:services['GuesthouseAgent'].StartType = '{starts}'\n$global:isBusy = {{ $true }}"
        ));
        let guest = Guest { more, ..guest_with_a_leftover_task(&tools) };
        let said = tools.story(&guest, &[Start(&good), HandOver]);
        let service = format!("GuesthouseAgent {OLD_AGENT} {starts} Running");
        assert_eq!(facts(&said, 1, "service"), [service], "{said}");
        one_agent(&said, 1, &format!("GuesthouseAgent {OLD_AGENT}"));
        assert_eq!(facts(&said, 1, "did"), ["took away the task guesthouse-handover"], "{said}");
        assert_eq!(facts(&said, 1, "task"), facts(&said, 0, "task")[..1], "{said}");
        let why = " FAILED: the agent still worked for the host after 1 s, so this waits for a later start; the service runs the program it had";
        assert!(answer_of(&said, 1).ends_with(why), "{said}");
    }
}

/// A later start, in which nothing runs for the host, has it done.
#[test]
fn a_leftover_task_goes_with_the_next_hand_over_that_has_the_turn() {
    if shell().is_none() {
        return;
    }
    let good = with_program("program 2");
    let more = with_more(
        "$global:isBusy = { -not $global:restarted }
        $global:begin = ${function:Start-Step}
        function Start-Step([string]$Name) { if ($Name -eq 'restart') { $global:restarted = $true }; & $global:begin $Name }",
    );
    let tools = Tools::new();
    let guest = Guest { more, ..guest_with_a_leftover_task(&tools) };
    let steps = [Start(&good), HandOver, Restart, Start(&good), HandOver, Start(&good), Restart];
    let said = tools.story(&guest, &steps);
    one_agent(&said, 2, &format!("GuesthouseAgent {OLD_AGENT}"));
    assert!(answer_of(&said, 4).ends_with(" handed over"), "{said}");
    assert!(facts(&said, 4, "task").is_empty(), "{said}");
    assert!(answer_of(&said, 5).starts_with("tools current"), "{said}");
    one_agent(&said, 6, &format!("GuesthouseAgent {}", made(&tools, "guesthouse-agent")[0]));
}

/// With the turn, too, it is the service that goes on, and not the older agent of the task.
#[test]
fn a_new_program_that_fails_leaves_the_service_the_agent_and_not_a_leftover_task() {
    if shell().is_none() {
        return;
    }
    let (broken, good) = (with_program("broken program 1"), with_program("program 2"));
    for starts in ["Automatic", "Manual", "Disabled"] {
        let tools = Tools::new();
        let more = with_more(&format!("$global:services['GuesthouseAgent'].StartType = '{starts}'"));
        let guest = Guest { more, ..guest_with_a_leftover_task(&tools) };
        let said = tools.story(&guest, &[Start(&broken), HandOver, Restart, Start(&good), HandOver, Restart]);
        let why = "did not listen within 1 s; the service runs the program it had";
        assert!(answer_of(&said, 1).ends_with(why), "{said}");
        for number in [1, 2] {
            let service = format!("GuesthouseAgent {OLD_AGENT} Automatic Running");
            assert_eq!(facts(&said, number, "service"), [service], "{said}");
            one_agent(&said, number, &format!("GuesthouseAgent {OLD_AGENT}"));
        }
        assert!(answer_of(&said, 4).ends_with(" handed over"), "{said}");
        assert!(facts(&said, 4, "task").is_empty(), "{said}");
        one_agent(&said, 5, &format!("GuesthouseAgent {}", made(&tools, "guesthouse-agent")[0]));
    }
}

/// Where the service has the program already, only the task has to go, and that takes nobody's turn.
#[test]
fn a_leftover_task_goes_while_the_service_works_for_the_host() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let good = with_program("program 2");
    tools.story(&older_guest(&tools), &[Start(&good), HandOver, Restart, Start(&good)]);
    let new = made(&tools, "guesthouse-agent");
    assert_eq!(new.len(), 1);
    let guest = guest_with_a_leftover_task(&tools);
    let guest = Guest { more: "$global:isBusy = { $true }", ..guest };
    fs::remove_file(tools.program().join(OLD_AGENT)).unwrap();
    let said = tools.story(&guest, &[Start(&good), HandOver, Start(&good), Restart]);
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
    let did = facts(&said, 1, "did");
    assert!(did.contains(&"took away the task gpupv-agent"), "{said}");
    assert!(!did.iter().any(|did| did.contains("the service") || did.contains(" starts ")), "{said}");
    assert!(answer_of(&said, 2).starts_with("tools current"), "{said}");
    for number in [1, 3] {
        one_agent(&said, number, &format!("GuesthouseAgent {}", new[0]));
    }
}

/// After a hand-over that was ended while it tried a program, that one's agent serves the host.
#[test]
fn a_program_left_on_trial_is_not_ended_while_it_works_for_the_host() {
    if shell().is_none() {
        return;
    }
    let good = with_program("program 2");
    let on_trial = "$global:begin = ${function:Start-Step}
        function Start-Step([string]$Name) {
            if ($Name -eq 'hand-over') {
                End-Process $global:services['GuesthouseAgent'].ProcessId
                Add-Service 'GuesthouseAgentTrial' $global:services['GuesthouseAgent'].PathName 'Manual'
                Run-Service $global:services['GuesthouseAgentTrial']
            }
            & $global:begin $Name
        }";
    for is_busy in [true, false] {
        let tools = Tools::new();
        let more = with_more(&format!("{on_trial}\n$global:isBusy = {{ ${is_busy} }}"));
        let guest = Guest { more, ..older_guest(&tools) };
        let said = tools.story(&guest, &[Start(&good), HandOver]);
        if is_busy {
            assert!(answer_of(&said, 1).contains(" FAILED: the agent still worked for the host"), "{said}");
            assert_eq!(facts(&said, 1, "did"), ["took away the task guesthouse-handover"], "{said}");
            one_agent(&said, 1, "GuesthouseAgentTrial");
        } else {
            assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
            assert_eq!(facts(&said, 1, "service").len(), 1, "{said}");
            one_agent(&said, 1, "GuesthouseAgent ");
        }
    }
}

/// A start itself never stops or removes a trial service that a cut-off hand-over left serving the host:
/// the hand-over takes it away once it has the turn, whether the main service gets a new program or keeps
/// its own, and with a leftover task beside it too.
#[test]
fn a_start_leaves_a_running_trial_alone_until_a_hand_over_gets_the_turn() {
    if shell().is_none() {
        return;
    }
    let good = with_program("program 2");
    for (same_program, with_task) in [(false, false), (true, false), (true, true)] {
        let tools = Tools::new();
        tools.run(&Guest::default(), &FIRST);
        tools.write(&[("ProgramData/Guesthouse/token.txt", "0011")]);
        if with_task {
            tools.write(&[("Program Files/Guesthouse/agent.ps1", "the script agent")]);
        }
        let files = if same_program { &FIRST } else { &good };
        let task_args = "-NoProfile -ExecutionPolicy Bypass -Command \"if ((Get-Service -Name GuesthouseAgent \
            -ErrorAction SilentlyContinue).StartType -eq 'Automatic') { exit }; & 'PROGRAMS/agent.ps1'\"";
        let more = "End-Process $global:services['GuesthouseAgent'].ProcessId
            $trialCopy = Join-Path $programs 'guesthouse-agent-ffffffffffff.exe'
            [IO.File]::WriteAllText($trialCopy, 'program 2')
            Add-Service 'GuesthouseAgentTrial' \"`\"$trialCopy`\" `\"$data`\"\" 'Manual'
            Run-Service $global:services['GuesthouseAgentTrial']
            $global:handovers = 0
            $global:isBusy = { $global:handovers -lt 2 }
            $global:begin = ${function:Start-Step}
            function Start-Step([string]$Name) {
                if ($Name -eq 'hand-over') { $global:handovers++ }
                & $global:begin $Name
            }";
        let guest = Guest {
            service: true,
            task: with_task.then_some(("powershell.exe", task_args)),
            more,
            ..Guest::default()
        };
        let steps = [Start(files), HandOver, Start(files), HandOver, Start(files), Start(files)];
        let said = tools.story(&guest, &steps);

        // Neither start touches the trial service while it serves the host.
        for number in [0, 2] {
            assert!(answer_of(&said, number).starts_with("handing over (agent "), "{said}");
            assert!(
                !facts(&said, number, "did").iter().any(|line| line.contains("GuesthouseAgentTrial")),
                "{said}"
            );
            one_agent(&said, number, "GuesthouseAgentTrial");
        }
        // Without the turn the hand-over leaves the trial running and the main service Automatic.
        assert!(answer_of(&said, 1).contains(" FAILED: the agent still worked for the host"), "{said}");
        assert_eq!(facts(&said, 1, "did"), ["took away the task guesthouse-handover"], "{said}");
        assert!(
            facts(&said, 1, "service")
                .iter()
                .any(|line| line.starts_with("GuesthouseAgent ") && line.ends_with(" Automatic Stopped")),
            "{said}"
        );
        one_agent(&said, 1, "GuesthouseAgentTrial");

        // Once idle, the hand-over takes the trial away and puts the main service back on the port.
        assert!(answer_of(&said, 3).ends_with(" handed over"), "{said}");
        let hand_did = facts(&said, 3, "did");
        assert!(hand_did.contains(&"stopped the service GuesthouseAgentTrial"), "{said}");
        assert!(hand_did.contains(&"deleted the service GuesthouseAgentTrial"), "{said}");
        let kept = made(&tools, "guesthouse-agent");
        assert_eq!(kept.len(), 1, "{kept:?} {said}");
        assert_eq!(
            facts(&said, 3, "service"),
            [format!("GuesthouseAgent {} Automatic Running", kept[0])],
            "{said}"
        );
        assert!(facts(&said, 3, "task").is_empty(), "{said}");
        assert!(!has_file(&said, 3, "guesthouse-agent-ffffffffffff.exe"), "{said}");
        assert!(has_file(&said, 3, "agent.lock"), "{said}");
        assert!(!has_file(&said, 3, "handover.lock") && !has_file(&said, 3, "waiting.lock"), "{said}");
        one_agent(&said, 3, &format!("GuesthouseAgent {}", kept[0]));

        // Settled now: further starts stay at "tools current" and never loop into a hand-over.
        assert!(answer_of(&said, 4).starts_with("tools current"), "{said}");
        assert!(answer_of(&said, 5).starts_with("tools current (agent "), "{said}");
        assert!(facts(&said, 5, "task").is_empty(), "{said}");
        assert!(
            !facts(&said, 5, "did").iter().any(|line| line.contains("handover") || line.contains("service")),
            "{said}"
        );
    }
}

/// With the main service already running the right program, a leftover trial still goes only through the
/// hand-over under the lock: nothing else is stopped, without the lock all stays for a later start, and
/// once it is gone further starts do not hand over again.
#[test]
fn a_leftover_trial_goes_without_stopping_a_settled_service() {
    if shell().is_none() {
        return;
    }
    for (trial_runs, with_task) in [(false, false), (true, false), (false, true)] {
        let tools = Tools::new();
        tools.run(&Guest::default(), &FIRST);
        let current = made(&tools, "guesthouse-agent").remove(0);
        tools.write(&[("ProgramData/Guesthouse/token.txt", "0011")]);
        if with_task {
            tools.write(&[("Program Files/Guesthouse/agent.ps1", "the script agent")]);
        }
        let task_args = "-NoProfile -ExecutionPolicy Bypass -Command \"if ((Get-Service -Name GuesthouseAgent \
            -ErrorAction SilentlyContinue).StartType -eq 'Automatic') { exit }; & 'PROGRAMS/agent.ps1'\"";
        let start_trial =
            if trial_runs { "Run-Service $global:services['GuesthouseAgentTrial']" } else { "" };
        let more = Box::leak(
            format!(
                "$trialCopy = Join-Path $programs 'guesthouse-agent-ffffffffffff.exe'
                [IO.File]::WriteAllText($trialCopy, 'program 2')
                Add-Service 'GuesthouseAgentTrial' \"`\"$trialCopy`\" `\"$data`\"\" 'Manual'
                {start_trial}
                $global:handovers = 0
                $global:isBusy = {{ $global:handovers -lt 2 }}
                $global:begin = ${{function:Start-Step}}
                function Start-Step([string]$Name) {{
                    if ($Name -eq 'hand-over') {{ $global:handovers++ }}
                    & $global:begin $Name
                }}
                $global:change = ${{function:Change}}
                function Change([string]$What) {{
                    if ($What -like '*the service*') {{ $global:did.Add(\"turn $(Test-Shut 'handover.lock') $(Test-Shut 'agent.lock') as it $What\") }}
                    & $global:change $What
                }}"
            )
            .into_boxed_str(),
        );
        let guest = Guest {
            service: true,
            task: with_task.then_some(("powershell.exe", task_args)),
            more,
            ..Guest::default()
        };
        let steps = [Start(&FIRST), HandOver, Start(&FIRST), HandOver, Start(&FIRST), Start(&FIRST)];
        let said = tools.story(&guest, &steps);

        for number in [0, 2] {
            assert!(answer_of(&said, number).starts_with("handing over (agent "), "{said}");
            assert!(
                !facts(&said, number, "did").iter().any(|line| line.contains("GuesthouseAgentTrial")),
                "{said}"
            );
            assert_eq!(facts(&said, number, "service").len(), 2, "{said}");
            one_agent(&said, number, &format!("GuesthouseAgent {current}"));
        }
        // Without the turn nothing is stopped or deleted.
        assert!(answer_of(&said, 1).contains(" FAILED: the agent still worked for the host"), "{said}");
        assert_eq!(facts(&said, 1, "did"), ["took away the task guesthouse-handover"], "{said}");
        assert_eq!(facts(&said, 1, "service").len(), 2, "{said}");
        one_agent(&said, 1, &format!("GuesthouseAgent {current}"));

        // With the turn only the trial goes; the main service is never stopped or started anew.
        assert!(answer_of(&said, 3).ends_with(" handed over"), "{said}");
        let hand_did = facts(&said, 3, "did");
        let turns: Vec<_> = hand_did.iter().filter(|line| line.starts_with("turn ")).collect();
        assert_eq!(turns.len(), if trial_runs { 2 } else { 1 }, "{said}");
        assert!(turns.iter().all(|line| line.starts_with("turn True True ")), "{said}");
        assert!(hand_did.contains(&"deleted the service GuesthouseAgentTrial"), "{said}");
        if trial_runs {
            assert!(hand_did.contains(&"stopped the service GuesthouseAgentTrial"), "{said}");
        } else {
            assert!(!hand_did.iter().any(|line| line.starts_with("stopped the service")), "{said}");
        }
        assert!(
            !hand_did.iter().any(|line| line.ends_with(" GuesthouseAgent")
                || line.starts_with("GuesthouseAgent ")
                || line.starts_with("started the service")
                || line.starts_with("made the service")),
            "main service must stay untouched: {said}"
        );
        assert_eq!(
            facts(&said, 3, "service"),
            [format!("GuesthouseAgent {current} Automatic Running")],
            "{said}"
        );
        assert!(facts(&said, 3, "task").is_empty(), "{said}");
        assert!(!has_file(&said, 3, "guesthouse-agent-ffffffffffff.exe"), "{said}");
        assert!(has_file(&said, 3, "agent.lock"), "{said}");
        assert!(!has_file(&said, 3, "handover.lock") && !has_file(&said, 3, "waiting.lock"), "{said}");
        one_agent(&said, 3, &format!("GuesthouseAgent {current}"));

        assert!(answer_of(&said, 4).starts_with("tools current"), "{said}");
        assert!(answer_of(&said, 5).starts_with("tools current (agent "), "{said}");
        assert!(facts(&said, 5, "task").is_empty(), "{said}");
        assert!(
            !facts(&said, 5, "did").iter().any(|line| line.contains("handover") || line.contains("service")),
            "{said}"
        );
    }
}

/// A guest from before the service, whose task runs a script.
#[test]
fn the_task_that_ran_a_script_gives_way_to_the_service() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.write(&[
        ("Program Files/Guesthouse/agent.ps1", "the script agent"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    let arguments = r#"-NoProfile -ExecutionPolicy Bypass -File "PROGRAMS/agent.ps1""#;
    let guest = Guest { task: Some(("powershell.exe", arguments)), ..Guest::default() };
    let broken = with_program("broken program 1");
    let steps = [
        Start(&broken),
        HandOver,
        Restart,
        Restart,
        Start(&FIRST),
        HandOver,
        Restart,
        Start(&FIRST),
        Restart,
    ];
    let said = tools.story(&guest, &steps);
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    assert!(
        facts(&said, 0, "service")[0].ends_with(" Manual Stopped"),
        "only one starts with Windows: {said}"
    );
    for number in 0..6 {
        one_agent(&said, number, "gpupv-agent");
    }

    // What this agent has to do can't be seen, and it knows nothing of the files, so it is left alone.
    let why =
        " FAILED: no agent was waiting after 1 s, so this waits for a later start; the task runs the agent";
    let began = |number| -> String {
        let task = facts(&said, number, "task")[0];
        task.strip_prefix("gpupv-agent Running: powershell.exe -NoProfile -ExecutionPolicy Bypass -Command ")
            .unwrap_or_else(|| panic!("{task} {said}"))
            .to_owned()
    };
    for number in [1, 5] {
        assert!(answer_of(&said, number).ends_with(why), "{said}");
        assert!(!facts(&said, number, "did").contains(&"stopped the task gpupv-agent"), "{said}");
        assert!(facts(&said, number, "service")[0].ends_with(" Manual Stopped"), "{said}");
        let task = began(number);
        assert!(task.starts_with("\"& '") && task.contains("handover.ps1' -Data '"), "{said}");
        assert!(task.contains(" -BeforeAgent; if (") && task.ends_with("agent.ps1'\""), "{said}");
    }

    // The next start of Windows does it before that agent runs, and tries a program only once.
    let failed = answer_of(&said, 2);
    let why = " FAILED: the new program's agent did not listen within 1 s; the task runs the agent";
    assert!(failed.ends_with(why), "{said}");
    assert!(facts(&said, 2, "service")[0].ends_with(" Disabled Stopped"), "{said}");
    let task = began(2);
    assert!(task.starts_with("\"if (") && task.ends_with("agent.ps1'\""), "{said}");
    assert!(task.contains(".StartType -eq 'Automatic') { exit }; & '"), "{said}");
    assert!(facts(&said, 3, "said").is_empty(), "{said}");

    assert!(answer_of(&said, 6).ends_with(" handed over"), "{said}");
    assert!(facts(&said, 6, "task").is_empty(), "{said}");
    assert!(!facts(&said, 6, "process").iter().any(|line| line.contains("agent.ps1")), "{said}");
    assert!(facts(&said, 6, "service")[0].ends_with(" Automatic Running"), "{said}");
    one_agent(&said, 6, "GuesthouseAgent");
    assert!(has_file(&said, 6, "agent.ps1") && !has_file(&said, 7, "agent.ps1"), "{said}");
    assert!(
        answer_of(&said, 7).starts_with("tools current; took away agent.ps1; the session helper is new"),
        "{said}"
    );
    one_agent(&said, 8, "GuesthouseAgent");
}

/// An install in which the service couldn't be made has a task that runs the program itself.
#[test]
fn the_task_that_ran_the_program_gives_way_or_comes_back() {
    if shell().is_none() {
        return;
    }
    // setup.ps1 is another part of the install. Where it is there, it has to make the task this expects.
    if let Ok(setup) = fs::read_to_string(guest_script("setup.ps1")) {
        assert!(
            setup.contains("-Argument 'agent'"),
            "the task setup.ps1 makes runs the program as the agent"
        );
    }
    let tools = Tools::new();
    tools.write(&[
        ("Program Files/Guesthouse/guesthouse-guest.exe", "program 5"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    let guest = Guest {
        task: Some(("PROGRAMS/guesthouse-guest.exe", "agent")),
        // The same program runs as other things than the agent, which are nobody's to end.
        more: "$own = Join-Path $programs 'guesthouse-guest.exe'
            [void](New-Process $own \"`\"$own`\" viewer files\" 4)",
        ..Guest::default()
    };
    let broken = with_program("broken program 2");
    let good = with_program("program 2");
    let steps =
        [Start(&broken), HandOver, Start(&broken), HandOver, Start(&good), HandOver, Start(&good), Restart];
    let said = tools.story(&guest, &steps);
    // The program that failed never had the older one's place, which the task runs again.
    for number in [1, 3] {
        assert!(answer_of(&said, number).ends_with("; the task runs the agent"), "{said}");
        let task = facts(&said, number, "task")[0];
        assert!(task.starts_with("gpupv-agent Running") && task.ends_with(" agent | Out-Null\""), "{said}");
        assert!(facts(&said, number, "service")[0].ends_with(" Disabled Stopped"), "{said}");
        one_agent(&said, number, "gpupv-agent");
    }
    assert!(answer_of(&said, 5).ends_with(" handed over"), "{said}");
    assert!(facts(&said, 5, "task").is_empty(), "{said}");
    one_agent(&said, 5, "GuesthouseAgent");
    let running = facts(&said, 5, "process");
    assert!(running.iter().any(|line| line.ends_with(" viewer files")), "{said}");
    assert_eq!(
        running.iter().filter(|line| line.contains("guesthouse-guest.exe\" agent")).count(),
        1,
        "{said}"
    );
    assert!(answer_of(&said, 6).starts_with("tools current; the session helper is new"), "{said}");
    one_agent(&said, 7, "GuesthouseAgent");
    assert_eq!(fs::read_to_string(tools.program().join("guesthouse-guest.exe")).unwrap(), "program 2");
}

/// A task this can't read, or a service that is gone, leaves things as they are.
#[test]
fn a_task_nobody_knows_is_left_alone() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.write(&[
        ("Program Files/Guesthouse/agent.ps1", "the script agent"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    let guest = Guest {
        task: Some(("powershell.exe", "-File \"PROGRAMS/agent.ps1\"")),
        more: "$global:tasks['gpupv-agent'].Actions[0].Arguments = '-EncodedCommand AAAA'",
        ..Guest::default()
    };
    let said = tools.story(&guest, &[Start(&FIRST), HandOver]);
    let why = "can't be told what the task gpupv-agent runs; the task runs the agent";
    assert!(answer_of(&said, 1).ends_with(why), "{said}");
    assert_eq!(facts(&said, 1, "did"), ["took away the task guesthouse-handover"], "{said}");
    one_agent(&said, 1, "gpupv-agent");
}

/// Anyone may make a task of the older agent's name. Only SYSTEM's counts.
#[test]
fn somebodys_own_task_of_that_name_is_not_the_agents() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    let more =
        "Add-Task 'gpupv-agent' ([pscustomobject]@{ Execute = 'evil.exe'; Arguments = '' }) 'Interactive'";
    let said = tools.run(&Guest { service: true, more, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("tools current (agent "), "{said}");
}

/// While a hand-over runs, or after one that was cut off.
#[test]
fn a_start_waits_for_a_hand_over_and_clears_up_after_one_that_ended() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let said = tools.story(&guest, &[Start(&FIRST), Start(&FIRST)]);
    assert!(answer_of(&said, 1).starts_with("handover running (agent "), "{said}");
    assert!(facts(&said, 1, "did").is_empty(), "{said}");
    let left = Guest {
        more: "Add-Task 'guesthouse-handover' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
            Add-Service 'GuesthouseAgentTrial' '\"x\" \"y\"' 'Manual'",
        ..guest
    };
    let said = tools.story(&left, &[Start(&FIRST), HandOver]);
    assert!(answer(&said).starts_with("handing over"), "{said}");
    assert!(did(&said).contains(&"took away the task guesthouse-handover"), "{said}");
    assert!(!did(&said).iter().any(|line| line.contains("GuesthouseAgentTrial")), "{said}");
    assert!(facts(&said, 1, "did").contains(&"deleted the service GuesthouseAgentTrial"), "{said}");
    assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
    assert_eq!(facts(&said, 1, "service").len(), 1, "{said}");
}

/// The power goes before any one change of a start or of the hand-over after it. Windows then starts
/// one agent, with a program that is there and works, whether or not its registry got to the disk.
#[test]
fn a_power_cut_anywhere_leaves_one_agent() {
    if shell().is_none() {
        return;
    }
    let from_service = |tools: &Tools| older_guest(tools);
    let from_task = |tools: &Tools| {
        tools.write(&[
            ("Program Files/Guesthouse/agent.ps1", "the script agent"),
            ("ProgramData/Guesthouse/token.txt", "0011"),
        ]);
        let arguments = r#"-NoProfile -File "PROGRAMS/agent.ps1""#;
        Guest { task: Some(("powershell.exe", arguments)), ..Guest::default() }
    };
    let from_program = |tools: &Tools| {
        tools.write(&[
            ("Program Files/Guesthouse/guesthouse-guest.exe", "program 5"),
            ("ProgramData/Guesthouse/token.txt", "0011"),
        ]);
        Guest { task: Some(("PROGRAMS/guesthouse-guest.exe", "agent")), ..Guest::default() }
    };
    let from_both =
        |tools: &Tools| Guest { more: with_more("$global:changes = 0"), ..guest_with_a_leftover_task(tools) };
    let guests: [&(dyn Fn(&Tools) -> Guest + Sync); 4] =
        [&from_service, &from_task, &from_program, &from_both];
    std::thread::scope(|scope| {
        for guest in guests {
            for program in ["program 1", "broken program 1"] {
                scope.spawn(move || cut_everywhere(guest, program));
            }
        }
    });
}

fn cut_everywhere(guest: &(dyn Fn(&Tools) -> Guest + Sync), program: &'static str) {
    let files = with_program(program);
    for cut_at in 1..200 {
        let tools = Tools::new();
        let guest = guest(&tools);
        let said = tools.story_cut(&guest, &[Start(&files), HandOver, Restart, Start(&files)], cut_at);
        if !said.stdout.contains("cut before: ") {
            assert!(cut_at > 10, "this cut nothing: {said}");
            return;
        }
        let starts: Vec<&str> =
            said.lines().into_iter().filter(|line| line.starts_with("next start ")).collect();
        assert_eq!(starts.len(), 2, "{said}");
        for start in starts {
            let agents = start.split_once(": ").map_or("", |(_, agents)| agents);
            assert!(!agents.contains(',') && agents.ends_with(" works"), "cut {cut_at}: {start} {said}");
        }
    }
    panic!("the story never ended");
}
