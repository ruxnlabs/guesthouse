//! A start keeps the guest's tools as this app has them, and waits for the agent that comes of it.

use super::*;
use crate::actions::boot;
use crate::actions::tests::{machine, plain_task_context, with_vm_running};
use crate::agent::stand_in::ScriptedAgent;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::sync::Arc;

/// Runs the step with the guest answering so, and says what the guest was asked and what the log says.
fn kept(scratch: &Scratch, answers: &[&str]) -> (Vec<String>, String) {
    let mut context = plain_task_context(scratch);
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), format!("the {name}"));
    }
    let agent = Arc::new(ScriptedAgent::answering(answers));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    let host = RecordingHost::default();
    keep_guest_tools(&Task::new(&context, &host, "start", vm));
    let asked = agent.requests.lock().unwrap().iter().map(|(_, _, script)| script.clone()).collect();
    (asked, fs::read_to_string(context.paths.log_file()).unwrap_or_default())
}

#[test]
fn the_guest_is_sent_every_file_the_apps_version_and_the_script() {
    let scratch = Scratch::new();
    let (asked, log) = kept(&scratch, &["tools current (agent 4242)\r\n"]);
    assert_eq!(asked.len(), 1, "nothing to wait for: {asked:?}");
    let mut sent = String::from("$files = @{\n");
    for name in FILES {
        let data = base64_encode(format!("the {name}").as_bytes());
        sent += &format!("    '{name}' = [Convert]::FromBase64String('{data}')\n");
    }
    assert_eq!(asked[0], format!("{sent}}}\n$refresh = @{{\n}}\n$version = '{VERSION}'\nkeep the tools"));
    assert!(log.contains(": guest tools: tools current (agent 4242)"), "{log}");
}

/// The sign-in tasks' scripts go too, under their names in the guest's program folder, so a copy a
/// guest made before keeps writing where this app reads.
#[test]
fn the_sign_in_scripts_go_with_them() {
    let scratch = Scratch::new();
    scratch.write("program/guest/setmode.ps1", "set the mode");
    scratch.write("program/display-driver/take-over-display.ps1", "take over");
    let (asked, _) = kept(&scratch, &["tools current (agent 1)"]);
    let refresh = format!(
        "$refresh = @{{\n    'setmode.ps1' = [Convert]::FromBase64String('{}')\n    'idd\\take-over-display.ps1' = [Convert]::FromBase64String('{}')\n}}\n",
        base64_encode(b"set the mode"),
        base64_encode(b"take over")
    );
    assert!(asked[0].contains(&refresh), "{}", asked[0]);
}

/// A hand-over is waited for to its end, through whichever agent answers meanwhile, as the first
/// may be one the hand-over goes on to stop, and what it said last is logged.
#[test]
fn a_hand_over_is_waited_for_to_its_end_and_its_word_logged() {
    let scratch = Scratch::new();
    let (asked, log) = kept(
        &scratch,
        &["handing over (agent 100)", "handover running\r\n", "", "2026-12-03T18:00:00 handed over\r\n"],
    );
    assert_eq!(asked.len(), 4, "{asked:?}");
    for script in &asked[1..] {
        assert!(script.contains("guesthouse-handover") && script.contains("handover.log"), "{script}");
    }
    assert!(log.contains("guest tools: handing over (agent 100)"), "{log}");
    assert!(log.contains("guest tools: hand-over: 2026-12-03T18:00:00 handed over"), "{log}");
}

/// A hand-over that ended without writing its own word leaves the line written before it began last,
/// which isn't taken for a word of this one.
#[test]
fn a_hand_over_that_wrote_nothing_is_logged_so() {
    let scratch = Scratch::new();
    let (_, log) = kept(&scratch, &["handing over (agent 100)", "2026-12-03T18:00:00 handing over\r\n"]);
    assert!(log.contains("guest tools: hand-over: it ended without saying how it went"), "{log}");
}

/// One a start before began is waited for too, and one that doesn't end in time is logged.
#[test]
fn a_hand_over_that_does_not_end_is_logged() {
    let scratch = Scratch::new();
    let (asked, log) = kept(&scratch, &["handover running (agent 5)"]);
    let polls = NEW_AGENT_WAIT.as_secs() / NEW_AGENT_POLL.as_secs();
    assert_eq!(asked.len() as u64, 1 + polls, "{}", asked.len());
    assert!(log.contains("guest tools: no end of the hand-over within 150 s"), "{log}");
}

/// The service's agent ends itself to take a new agent, so the next answer must come from another.
#[test]
fn a_new_agent_is_waited_for_and_no_verdict_is_asked() {
    let scratch = Scratch::new();
    let (asked, log) = kept(&scratch, &["agent updated (agent 7)", "", "8"]);
    assert_eq!(asked[1..], ["$PID", "$PID"]);
    assert!(log.contains("guest tools: agent updated (agent 7)"), "{log}");
    assert!(!log.contains("hand-over"), "{log}");
}

/// No agent after it: the start goes on and the log says so.
#[test]
fn an_agent_that_never_comes_back_is_logged() {
    let scratch = Scratch::new();
    let (asked, log) = kept(&scratch, &["agent updated (agent 7)"]);
    let polls = NEW_AGENT_WAIT.as_secs() / NEW_AGENT_POLL.as_secs();
    assert_eq!(asked.len() as u64, 1 + polls, "{}", asked.len());
    assert!(log.contains("guest tools: no agent answered within 150 s"), "{log}");
}

/// An old agent, a failure, a service installed to start with Windows, or no answer: no other
/// agent comes, so nothing to wait for.
#[test]
fn an_answer_that_brings_no_new_agent_ends_the_step() {
    for said in ["", "FAILED: the compiler said no (agent 7)", "tools installed (agent 7)", "agent updated"] {
        let scratch = Scratch::new();
        let (asked, _) = kept(&scratch, &[said]);
        assert_eq!(asked.len(), 1, "{said}: {asked:?}");
    }
}

#[test]
fn the_agents_process_is_read_from_the_end() {
    assert_eq!(agent_process("handing over (agent 3124)\r\n"), Some(3124));
    assert_eq!(agent_process("FAILED: (agent x) (agent 9)"), Some(9));
    assert_eq!(agent_process("tools current"), None);
}

/// A start brings the tools before anything else it asks of the guest, once the driver of the
/// agent's port is in.
#[test]
fn a_start_keeps_the_tools_first() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/display.ps1", "what the session sees");
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), "a tool");
    }
    let agent = Arc::new(ScriptedAgent::answering(&[
        "tools current (agent 1)\r\n",
        "3\n",
        "gpu working 1\n",
        "device missing",
        "",
        "screen basic 1920x1080 64 hdr 0",
        "",
        "screen 1920x1080\n",
        "",
        "screen basic 1920x1080 64 hdr 0",
    ]));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm.clone());
    boot(&mut task).unwrap();
    assert_eq!(task.error, "");
    let asked = agent.requests.lock().unwrap();
    assert!(asked[0].2.ends_with("keep the tools"), "{}", asked[0].2);
    assert!(asked[2].2.contains("Win32_VideoController"), "{}", asked[2].2);
}
